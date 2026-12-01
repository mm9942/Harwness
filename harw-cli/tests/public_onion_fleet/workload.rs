use std::os::unix::fs::DirBuilderExt;

use harw_node_listener::{DeviceRecord, DeviceRegistry, NodeListener, RegistryIdentityMapper};
use harw_node_transport::{NodeTransportServer, ServerOptions};
use harw_protocol::TurnEvent;
use harw_protocol::items::{AssistantMessageItem, ContentPart, TurnItem};
use harw_session_host::approvals::MemoryApprovals;
use harw_session_host::driver::{
    CancelSignal, DriverEvent, DriverFuture, EventSink, ExecutionAdmission, Setting, TurnDriver,
    TurnInput, TurnOutcome,
};
use harw_session_host::membership::{UserMembershipResolver, VerifiedUserMembership};
use harw_session_host::replay::{StoreTranscripts, TranscriptSource};
use harw_session_host::{ClientIdentity, HostConfig, HostError, SessionHost};
use harw_session_store::{RecordKind, TranscriptRecord, TranscriptStore};
use harw_session_ws::WsLimits;
use harw_types::{
    DeviceId, ItemId, NodeId, PermissionTier, SessionId, TenantId, ThreadId, ThreadRef, TurnId,
};
use harwness_sdk::fleet::FleetWorkerProfile;
use tokio::sync::Notify;

use super::*;

pub(super) const HOLD_PROMPT: &str = "keep this admitted work on its original worker";
const WORKSPACE_BUDGET: Duration = Duration::from_secs(30);

struct MemberBinding {
    binding: VerifiedUserMembership,
    trust: Arc<ProvisionedTrust>,
}

impl UserMembershipResolver for MemberBinding {
    fn resolve_current(
        &self,
        identity: &ClientIdentity,
    ) -> Result<Option<VerifiedUserMembership>, HostError> {
        let binding = &self.binding;
        Ok((identity.tenant.as_ref() == Some(&binding.tenant)
            && identity.device.as_ref() == Some(&binding.device)
            && identity.authenticated_node.as_ref() == Some(&binding.node)
            && identity.authenticated_key_fingerprint == Some(binding.key_fingerprint)
            && self.binding_is_current(binding)?)
        .then(|| binding.clone()))
    }

    fn binding_is_current(&self, binding: &VerifiedUserMembership) -> Result<bool, HostError> {
        Ok(binding == &self.binding && self.trust.owner_is_current(&self.trust.owner))
    }
}

#[derive(Default)]
struct ParkedTurn {
    started: Notify,
    release: Notify,
    persisted: Notify,
}

struct Driver {
    worker: String,
    transcripts: PathBuf,
    gate: Arc<ParkedTurn>,
}

impl TurnDriver for Driver {
    fn prepare_execution(&self, _: &SessionId, _: ExecutionAdmission) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn run_turn(
        &self,
        input: TurnInput,
        mut cancel: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async move {
            let turn = TurnId::from_str("fixture-turn");
            sink.emit(DriverEvent::Turn(TurnEvent::TurnStarted {
                turn_id: turn.clone(),
                thread_id: ThreadId::from_str("fixture-thread"),
            }));
            let parked = input.text == HOLD_PROMPT;
            if parked {
                self.gate.started.notify_one();
                tokio::select! {
                    () = self.gate.release.notified() => {}
                    _ = cancel.changed() => return Ok(TurnOutcome::Interrupted),
                }
            }
            let head = StoreTranscripts::new(TranscriptStore::new(&self.transcripts))
                .head(&input.session_id)?;
            let item = TurnItem::AssistantMessage(AssistantMessageItem {
                id: ItemId::from_str(format!("fixture-answer-{head}")),
                content: vec![ContentPart::Text {
                    text: format!("{} processed {}", self.worker, input.text),
                }],
                phase: Some(harw_types::MessagePhase::FinalAnswer),
            });
            let item_json = serde_json::to_value(&item)
                .map_err(|error| HostError::Protocol(error.to_string()))?;
            TranscriptStore::new(&self.transcripts).append(&TranscriptRecord::new(
                input.session_id,
                ThreadRef::from_str("fixture-thread"),
                head,
                jiff::Timestamp::now(),
                RecordKind::Item,
                item_json,
            ))?;
            sink.emit(DriverEvent::DurableAdvanced);
            sink.emit(DriverEvent::Turn(TurnEvent::ItemAdded {
                turn_id: turn.clone(),
                item,
            }));
            sink.emit(DriverEvent::Turn(TurnEvent::TurnCompleted {
                turn_id: turn,
                usage: None,
            }));
            if parked {
                self.gate.persisted.notify_one();
            }
            Ok(TurnOutcome::Completed)
        })
    }

    fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn model_name(&self, _: &SessionId) -> Option<String> {
        Some("deterministic-fixture".into())
    }
}

pub(super) struct Workload {
    pub(super) session: ConnectionProfile,
    pub(super) worker: FleetWorkerProfile,
    transcripts: PathBuf,
    gate: Arc<ParkedTurn>,
}

impl Workload {
    pub(super) async fn publish(
        root: &Path,
        site: &Site,
        runtime: &Arc<FleetRuntime>,
        trust: Arc<ProvisionedTrust>,
        verifier: Arc<dyn NodeVerifier>,
        sites: &RunningSites,
    ) -> TestResult<Self> {
        let label = format!("{}-sessions", site.binding.node);
        let state = root.join(format!("{label}-state"));
        let transcripts = root.join(format!("{label}-transcripts"));
        for dir in [&state, &transcripts] {
            std::fs::DirBuilder::new().mode(0o700).create(dir)?;
        }
        let server_config = OnionServerConfig::new(
            root.join(format!("{label}-onion-state")),
            root.join(format!("{label}-onion-cache")),
        );
        let locator = OnionServer::provision_identity(&server_config)?;
        let session = site.profile_at(&locator.to_string())?;
        let worker = FleetWorkerProfile::new(session.clone(), &site.binding.onion)?;
        let gate = Arc::new(ParkedTurn::default());
        let host = Arc::new(SessionHost::open(
            HostConfig::new(state.clone()),
            Arc::new(Driver {
                worker: site.binding.node.clone(),
                transcripts: transcripts.clone(),
                gate: gate.clone(),
            }),
            Arc::new(StoreTranscripts::new(TranscriptStore::new(&transcripts))),
            Arc::new(MemoryApprovals::new()),
        )?);
        let owner = &trust.owner;
        let binding = VerifiedUserMembership {
            user_id: owner.user.clone(),
            tenant: TenantId::try_from_str(&owner.tenant)?,
            device: DeviceId::try_from_str(&owner.device)?,
            node: NodeId::try_from_str(&owner.node)?,
            key_fingerprint: owner.fingerprint,
            issued_revision: owner.issued_revision,
        };
        DeviceRegistry::new(&state).enroll(&DeviceRecord {
            node_id: binding.node.clone(),
            device: binding.device.clone(),
            tenant: binding.tenant.clone(),
            tier: PermissionTier::Owner,
            revoked: false,
            label: binding.user_id.clone(),
            approve_optin: false,
        })?;
        host.install_user_memberships(Arc::new(MemberBinding { binding, trust }))?;
        let server =
            NodeTransportServer::new(site.node.local.clone(), verifier, ServerOptions::default())?;
        let mapper = Arc::new(RegistryIdentityMapper::new(&state));
        let listener = NodeListener::new(server, host.clone(), mapper, WsLimits::default());
        let activation = listener.activate_accepted()?;
        let intake = listener.intake();
        let live = Arc::new(AtomicBool::new(true));
        let admitted = live.clone();
        runtime.mount_hosted_turns(
            (*host).clone(),
            label.clone(),
            locator.to_string(),
            Arc::new(move || admitted.load(Ordering::Acquire)),
        )?;
        sites
            .add(&label, || {
                let (stop, retire) = oneshot::channel();
                let task = tokio::spawn(async move {
                    struct RetireOnDrop(Arc<AtomicBool>);
                    impl Drop for RetireOnDrop {
                        fn drop(&mut self) {
                            self.0.store(false, Ordering::Release);
                        }
                    }
                    let _live = RetireOnDrop(live);
                    let _activation = activation;
                    let incoming = move |stream| {
                        let intake = intake.clone();
                        async move {
                            let _ = intake.serve_onion(stream, Duration::from_secs(8)).await;
                        }
                    };
                    let mut retire = std::pin::pin!(retire);
                    let publisher = tokio::select! {
                        _ = retire.as_mut() => return Ok(()),
                        publisher = OnionServer::launch_verified(server_config, |_| {}, incoming) => publisher?,
                    };
                    let _ = retire.await;
                    publisher.stop_and_join().await;
                    Ok(())
                });
                RunningSite {
                    stop: Some(stop),
                    task: Some(task),
                }
            })
            .await;
        Ok(Self {
            session,
            worker,
            transcripts,
            gate,
        })
    }

    pub(super) async fn parked(&self) -> TestResult {
        tokio::time::timeout(WORKSPACE_BUDGET, self.gate.started.notified()).await?;
        Ok(())
    }

    pub(super) async fn release(&self) -> TestResult {
        self.gate.release.notify_one();
        tokio::time::timeout(WORKSPACE_BUDGET, self.gate.persisted.notified()).await?;
        Ok(())
    }

    pub(super) fn transcript(
        &self,
        id: &harwness_sdk::SessionId,
    ) -> TestResult<Vec<TranscriptRecord>> {
        let id = SessionId::try_from_str(id.as_str())?;
        let source = StoreTranscripts::new(TranscriptStore::new(&self.transcripts));
        Ok(source.read_from(&id, 0, 10)?)
    }
}

impl Drop for Workload {
    fn drop(&mut self) {
        self.gate.release.notify_one();
    }
}
