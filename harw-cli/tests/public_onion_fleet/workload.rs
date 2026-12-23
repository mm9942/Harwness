use std::os::unix::fs::DirBuilderExt;

use harw_core::{ModelError, ModelFuture, ModelProvider, ModelRequest, ModelResponse};
use harw_local_host::{LocalCoreFactory, ToolSurface, open_durable_stores, runtime_spec};
use harw_node_listener::{
    DeviceRecord, DeviceRegistry, IdentityMapper, ListenerError, MapFuture, NodeListener,
    RegistryIdentityMapper,
};
use harw_node_transport::{AuthenticatedPeer, NodeTransportServer, ServerOptions};
use harw_protocol::items::{ContentPart, TurnItem};
use harw_runtime::EntryKind;
use harw_session_driver::{CoreDriverConfig, CoreTurnDriver};
use harw_session_host::membership::{UserMembershipResolver, VerifiedUserMembership};
use harw_session_host::replay::{StoreTranscripts, TranscriptSource};
use harw_session_host::{ClientIdentity, ConnectionId, HostConfig, HostError, SessionHost};
use harw_session_store::{RecordKind, TranscriptStore};
use harw_session_ws::WsLimits;
use harw_types::{
    ApprovalActor, DeviceId, IngressSurface, NodeId, PermissionTier, Principal, PrincipalKind,
    SessionId, TenantId,
};
use harwness_sdk::fleet::FleetWorkerProfile;
use tokio::sync::Notify;

use super::*;

pub(super) const HOLD_PROMPT: &str = "keep this admitted work on its original worker";
const WORKSPACE_BUDGET: Duration = Duration::from_secs(30);
const MODEL: &str = "deterministic-fleet-fixture";

struct MemberBinding {
    binding: VerifiedUserMembership,
    trust: Arc<ProvisionedTrust>,
}

impl MemberBinding {
    fn is_current_owner(&self, identity: &ClientIdentity) -> bool {
        identity.principal.tier() == PermissionTier::Owner
            && self
                .resolve_current(identity)
                .is_ok_and(|member| member.is_some())
    }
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

struct WorkloadIdentityMapper {
    registry: RegistryIdentityMapper,
    member: Arc<MemberBinding>,
}

impl IdentityMapper for WorkloadIdentityMapper {
    fn map(&self, peer: &AuthenticatedPeer, connection: ConnectionId) -> MapFuture<'_> {
        let mapped = self.registry.map(peer, connection);
        Box::pin(async move {
            let mut identity = mapped.await?;
            let binding = &self.member.binding;
            if identity.authenticated_node.as_ref() == Some(&binding.node) {
                // This member uses the same pinned identity as the TLS verifier.
                identity.authenticated_key_fingerprint = Some(binding.key_fingerprint);
                if !self.member.is_current_owner(&identity) {
                    return Err(ListenerError::UnknownPeer);
                }
            }
            Ok(identity)
        })
    }

    #[cfg(feature = "onion-fleet-process")]
    fn operator_command_identity_current(&self, identity: &ClientIdentity) -> bool {
        self.member.is_current_owner(identity) && self.registry.enrolled_human_identity(identity)
    }
}

#[derive(Default)]
pub(super) struct ParkedTurn {
    started: Notify,
    release: Notify,
}

struct EchoProvider {
    worker: String,
    gate: Arc<ParkedTurn>,
}

impl ModelProvider for EchoProvider {
    fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
        Box::pin(async move {
            let text = request
                .history
                .last_user_text()
                .ok_or(ModelError::EmptyResponse)?;
            if text == HOLD_PROMPT {
                self.gate.started.notify_one();
                self.gate.release.notified().await;
            }
            Ok(ModelResponse::text(format!(
                "{} processed {text}",
                self.worker
            )))
        })
    }

    fn pinned_model_id(&self) -> Option<String> {
        Some(MODEL.into())
    }
}

pub(super) fn production_session_host(
    state: &Path,
    transcripts: &Path,
    worker: &str,
    gate: Arc<ParkedTurn>,
) -> TestResult<SessionHost> {
    let home = state.join("runtime-home");
    let workspace = state.join("workspace");
    std::fs::DirBuilder::new().mode(0o700).create(&workspace)?;
    std::fs::write(workspace.join("Cargo.toml"), "[workspace]\n")?;
    let profile = harw_home::ensure_home(&home)?.profile_dir;
    let config_file = profile.join("config.toml");
    let prior = std::fs::read_to_string(&config_file)?;
    std::fs::write(config_file, format!("default_model = \"{MODEL}\"\n{prior}"))?;
    std::fs::write(
        profile.join(format!("models/{MODEL}.toml")),
        format!("id = \"{MODEL}\"\nprovider = \"{MODEL}\"\ncontext_window = 200000\n"),
    )?;
    let principal = Principal::trusted_ingress(
        PrincipalKind::Human,
        "fixture-runtime-owner",
        IngressSurface::Gateway,
        PermissionTier::Operator,
    );
    let spec = runtime_spec(EntryKind::SessionHost, &home, &workspace, principal);
    let factory = Arc::new(
        LocalCoreFactory::new(
            Arc::new(EchoProvider {
                worker: worker.into(),
                gate,
            }),
            transcripts,
            spec,
            ApprovalActor::Operator {
                id: "fixture-runtime-owner".into(),
            },
        )
        .with_tool_surface(ToolSurface::default()),
    );
    let driver = Arc::new(CoreTurnDriver::with_factory(
        CoreDriverConfig::new(transcripts.to_path_buf()),
        factory,
    )?);
    let stores = open_durable_stores(transcripts, state)?;
    Ok(SessionHost::open(
        HostConfig::new(state.to_path_buf()),
        driver,
        stores.transcripts,
        stores.approvals,
    )?)
}

pub(super) struct Workload {
    pub(super) session: ConnectionProfile,
    pub(super) worker: FleetWorkerProfile,
    transcripts: PathBuf,
    gate: Arc<ParkedTurn>,
}

#[derive(Clone)]
pub(super) struct SessionEnrollment<'a> {
    pub(super) trust: Arc<ProvisionedTrust>,
    pub(super) outsider: &'a NodeId,
    pub(super) verifier: Arc<dyn NodeVerifier>,
}

impl Workload {
    pub(super) async fn publish(
        root: &Path,
        site: &Site,
        runtime: &Arc<FleetRuntime>,
        enrollment: SessionEnrollment<'_>,
        sites: &RunningSites,
        #[cfg(feature = "onion-fleet-process")] commands: Option<
            Arc<harw_terminal::operator_command::OperatorCommandService>,
        >,
    ) -> TestResult<Self> {
        let SessionEnrollment {
            trust,
            outsider,
            verifier,
        } = enrollment;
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
        let host = Arc::new(production_session_host(
            &state,
            &transcripts,
            &site.binding.node,
            gate.clone(),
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
        let registry = DeviceRegistry::new(&state);
        registry.enroll(&DeviceRecord {
            node_id: binding.node.clone(),
            device: binding.device.clone(),
            tenant: binding.tenant.clone(),
            tier: PermissionTier::Owner,
            revoked: false,
            label: binding.user_id.clone(),
            approve_optin: false,
        })?;
        registry.enroll(&DeviceRecord {
            node_id: outsider.clone(),
            device: DeviceId::try_from_str("other-tenant-fixture")?,
            tenant: TenantId::try_from_str("other-fixture-tenant")?,
            tier: PermissionTier::Observer,
            revoked: false,
            label: "different fixture tenant".into(),
            approve_optin: false,
        })?;
        let member = Arc::new(MemberBinding { binding, trust });
        host.install_user_memberships(member.clone())?;
        let server =
            NodeTransportServer::new(site.node.local.clone(), verifier, ServerOptions::default())?;
        let mapper = Arc::new(WorkloadIdentityMapper {
            registry: RegistryIdentityMapper::new(&state),
            member,
        });
        let listener = NodeListener::new(server, host.clone(), mapper, WsLimits::default());
        #[cfg(feature = "onion-fleet-process")]
        let has_commands = commands.is_some();
        #[cfg(feature = "onion-fleet-process")]
        let listener = match commands {
            Some(service) => listener.with_operator_commands(service)?,
            None => listener,
        };
        let live = Arc::new(AtomicBool::new(true));
        let admitted = live.clone();
        runtime.mount_hosted_turns(
            (*host).clone(),
            label.clone(),
            locator.to_string(),
            Arc::new(move || admitted.load(Ordering::Acquire)),
        )?;
        #[cfg(feature = "onion-fleet-process")]
        if has_commands {
            listener
                .intake()
                .install_fleet_processes(runtime.enable_fixed_processes()?)?;
        }
        publish_listener(sites, &label, server_config, listener, live).await?;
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

    pub(super) async fn release(
        &self,
        worker: &RemoteHarwness,
        id: &harwness_sdk::SessionId,
    ) -> TestResult {
        self.gate.release.notify_one();
        tokio::time::timeout(WORKSPACE_BUDGET, async {
            loop {
                if worker
                    .sessions()
                    .await?
                    .iter()
                    .any(|session| &session.id == id && session.state == "idle")
                {
                    return Ok::<(), harwness_sdk::SdkError>(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await??;
        Ok(())
    }

    pub(super) fn head(&self, id: &harwness_sdk::SessionId) -> TestResult<u64> {
        let id = SessionId::try_from_str(id.as_str())?;
        let source = StoreTranscripts::new(TranscriptStore::new(&self.transcripts));
        Ok(source.head(&id)?)
    }

    pub(super) fn has_answer(&self, id: &harwness_sdk::SessionId, exact: &str) -> TestResult<bool> {
        let id = SessionId::try_from_str(id.as_str())?;
        let source = StoreTranscripts::new(TranscriptStore::new(&self.transcripts));
        Ok(source.read_from(&id, 0, 128)?.into_iter().any(|record| {
            if record.kind != RecordKind::Item {
                return false;
            }
            match serde_json::from_value::<TurnItem>(record.payload) {
                Ok(TurnItem::AssistantMessage(message)) => message
                    .content
                    .iter()
                    .any(|part| matches!(part, ContentPart::Text { text } if text == exact)),
                _ => false,
            }
        }))
    }
}

impl Drop for Workload {
    fn drop(&mut self) {
        self.gate.release.notify_one();
    }
}

pub(super) async fn publish_listener(
    sites: &RunningSites,
    label: &str,
    server_config: OnionServerConfig,
    listener: NodeListener,
    live: Arc<AtomicBool>,
) -> TestResult {
    let activation = listener.activate_accepted()?;
    let intake = listener.intake();
    sites
        .add(label, || {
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
    Ok(())
}
