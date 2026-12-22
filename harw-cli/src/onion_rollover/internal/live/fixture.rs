use crate::onion_rollover::operator::exercise::Control;
use std::fs::DirBuilder;
use std::num::NonZeroU64;
use std::os::unix::fs::DirBuilderExt as _;
use std::{path::PathBuf, sync::OnceLock};

use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, ML_DSA_87_SIGNING, PqdsaKeyPair};
use harw_fsutil::{AtomicWriteOptions, write_atomic};
use harw_node_listener::internal_probe::InternalProbeIntake;
use harw_node_transport::{
    AuthHubNodeSigner, AuthHubSign, ML_DSA_65_SIGNATURE_LEN, NodeSigner, SignFuture, SignerError,
    node_key_fingerprint,
};
use harw_onion::{
    AcceptLimits, OnionLocator, OnionServer, OnionServerConfig, OnionServiceId,
    rotation::{LocatorGeneration, LocatorVersion},
};
use harw_protocol::onion_rollover::{
    Digest, HandoverState, RolloverPlane, RouteScope, RouteVersion, SignedOffer, VERSION, digest,
};
use harw_session_remote::{
    ConnectionProfile,
    internal_probe::InternalRecipient,
    rollover::{LocatorAuthority, PinMount, RolloverEnrollment},
};
use harw_types::{ContentDigest, NodeId, TenantId};
use serde_json::json;

use super::*;
use crate::onion_rollover::{
    KEY_FILE,
    internal::{OFFER_FILE, ProbePolicy},
    store::checkpoint,
};

pub(super) struct Signer(NodeId, PqdsaKeyPair);

impl NodeSigner for Signer {
    fn sign<'a>(&'a self, message: &'a [u8]) -> SignFuture<'a> {
        let mut signature = vec![0; ML_DSA_65_SIGNATURE_LEN];
        let result = self
            .1
            .sign(message, &mut signature)
            .map(|size| {
                signature.truncate(size);
                signature
            })
            .map_err(|_| SignerError::new("fixture signature failed"));
        Box::pin(std::future::ready(result))
    }
}

impl AuthHubSign for Signer {
    fn sign_with_key<'a>(
        &'a self,
        namespace: &'a str,
        id: &'a str,
        message: Vec<u8>,
    ) -> SignFuture<'a> {
        Box::pin(async move {
            if namespace != AuthHubNodeSigner::service_key_namespace() || id != self.0.as_str() {
                return Err(SignerError::new("wrong fixture service pin"));
            }
            self.sign(&message).await
        })
    }
}

pub(super) fn identity(name: &str) -> TestResult<(NodeIdentity, Arc<Signer>)> {
    let node_id = NodeId::try_from_str(name)?;
    let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)?;
    let identity = NodeIdentity {
        node_id: node_id.clone(),
        public_key: key.public_key().as_ref().to_vec(),
        key_ref: "fixture".into(),
    };
    Ok((identity, Arc::new(Signer(node_id, key))))
}

pub(super) fn spec(
    root: &Path,
    name: &str,
    service: &str,
    plane: OnionPlane,
    generation: u64,
    capacity: usize,
) -> TestResult<OnionServiceSpec> {
    let mut config =
        OnionServerConfig::new(root.join(name).join("state"), root.join(name).join("cache"));
    config.nickname = name.into();
    config.limits = AcceptLimits {
        max_circuits: capacity,
        max_streams: capacity,
        max_streams_per_circuit: 4,
        ..AcceptLimits::default()
    };
    for dir in [&config.state_dir, &config.cache_dir] {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    config.expected_locator = Some(OnionServer::provision_identity(&config)?);
    Ok(OnionServiceSpec {
        id: OnionServiceId::new(service)?,
        plane,
        locator_generation: LocatorGeneration::new(generation)?,
        config,
    })
}

pub(super) struct Deployment {
    pub(super) genesis: OnionServiceSpec,
    next: OnceLock<OnionLocator>,
    pub(super) operator: Option<Control>,
    pub(super) intake: InternalProbeIntake,
    pub(super) server: NodeIdentity,
    pub(super) peer: LocalNode,
    pub(super) anchor: Digest,
    pub(super) authority: Vec<u8>,
    pub(super) receipt: PathBuf,
    policy: ProbePolicy,
    config: PathBuf,
    directory: PathBuf,
    exchange: PathBuf,
    pins: PathBuf,
    floor: PathBuf,
    enrollment: RolloverEnrollment,
}

impl Deployment {
    pub(super) fn next(&self) -> TestResult<&OnionLocator> {
        self.next
            .get()
            .ok_or_else(|| "successor not yet staged".into())
    }

    pub(super) fn provision(root: &Path, gateway: &NodeIdentity) -> TestResult<Self> {
        Self::configure(root, gateway, false)
    }

    pub(super) fn configure(
        root: &Path,
        gateway: &NodeIdentity,
        supervised: bool,
    ) -> TestResult<Self> {
        let (server, hub) = identity("internal-owner")?;
        let (agent, agent_key) = identity("internal-peer")?;
        let signer = AuthHubNodeSigner::for_service(agent_key, &agent.node_id)?
            .with_self_check(agent.public_key.clone())?;
        let peer = LocalNode::new(agent, Arc::new(signer));
        let registry = serde_json::to_vec(&json!([{
            "node": peer.node_id(),
            "public_key_hex": data_encoding::HEXLOWER.encode(&peer.identity.public_key),
        }]))?;
        let policy = ProbePolicy {
            deployment: "signed-internal".into(),
            tenant: TenantId::try_from_str("acme")?,
            recipient: peer.node_id().clone(),
            enrollment_revision: NonZeroU64::MIN,
            policy_revision: NonZeroU64::MIN,
            peer_registry_digest: ContentDigest::of(&registry),
            additional: Vec::new(),
        };
        let service = "fixture-agent-internal";
        let genesis = spec(root, "agent-first", service, OnionPlane::Internal, 1, 12)?;
        let prior = genesis
            .config
            .expected_locator
            .clone()
            .ok_or("missing genesis")?;
        let next = OnceLock::new();
        let operator = supervised
            .then(|| Control::new(root, "internal", service, DRAIN_MS))
            .transpose()?;
        let node = peer.node_id().clone();
        let fingerprint = node_key_fingerprint(&peer.identity.public_key).ok_or("peer pin")?;
        let intake = InternalProbeIntake::new(
            genesis.id.clone(),
            LocatorVersion::new(LocatorGeneration::FIRST, prior.clone()),
            server.clone(),
            hub,
            gateway,
            [(node.clone(), peer.identity.public_key.clone())],
            move |id, key| *id == node && key == fingerprint,
        )?;
        let scope = RouteScope {
            deployment: policy.deployment.clone(),
            plane: RolloverPlane::Internal,
            service: service.into(),
            node: server.node_id.to_string(),
            transport_fingerprint: node_key_fingerprint(&server.public_key)
                .ok_or("Internal pin")?,
            tenant: policy.tenant.to_string(),
            recipient_node: peer.node_id().to_string(),
            recipient_fingerprint: fingerprint,
            enrollment_revision: 1,
            policy_revision: 1,
            authority_id: "agent-authority".into(),
            authority_version: 1,
        };
        let directory = root.join("agent-first");
        let custody = root.join("authority");
        let journal = root.join("controller");
        let exchange = root.join("exchange");
        let settings = root.join("settings");
        for dir in [&custody, &journal, &exchange, &settings] {
            DirBuilder::new().mode(0o700).create(dir)?;
        }
        let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
        let authority = key.public_key().as_ref().to_vec();
        write_atomic(
            &custody.join(KEY_FILE),
            key.to_pkcs8v1()?.as_ref(),
            AtomicWriteOptions::private(),
        )?;
        drop(key);
        let config = settings.join("rollover.json");
        let mut document = json!({
            "version": VERSION, "scope": scope, "provision": true,
            "authority_public_key_hex": data_encoding::HEXLOWER.encode(&authority),
            "authority_directory": custody, "journal_directory": journal,
            "exchange_directory": exchange, "offer_lifetime_ms": 1_800_000,
        });
        if let Some(control) = &operator {
            document["operator"] = json!(control.plan);
        } else {
            let storage = spec(root, "agent-next", service, OnionPlane::Internal, 2, 12)?.config;
            let locator = storage
                .expected_locator
                .clone()
                .ok_or("missing successor")?;
            document["candidate"] = json!({
                "locator": locator.to_string(), "state": storage.state_dir, "cache": storage.cache_dir,
                "nickname": storage.nickname,
            });
            document["commit"] = json!({"candidate_generation": 2, "drain_ms": DRAIN_MS});
            next.set(locator).map_err(|_| "duplicate generation")?;
        }
        write_atomic(
            &config,
            &serde_json::to_vec(&document)?,
            AtomicWriteOptions::private(),
        )?;
        let anchor = RouteVersion {
            generation: 1,
            locator: prior.to_string(),
        }
        .anchor(&scope, digest(&authority))?;
        let profile = ConnectionProfile::from_json(
            &json!({
                "version": 1, "label": "Agent fixture", "server_node_id": server.node_id,
                "server_public_key_hex": data_encoding::HEXLOWER.encode(&server.public_key),
                "onion": prior.to_string(),
            })
            .to_string(),
        )?;
        let pin = LocatorAuthority::from_trusted_key(
            scope.authority_id.clone(),
            scope.authority_version,
            authority.clone(),
        )?;
        let enrollment = RolloverEnrollment::from_trusted_profile(
            scope,
            &profile,
            &peer.identity,
            pin,
            LocatorGeneration::FIRST,
        )?;
        let pins = root.join("peer-pins");
        let floor = root.join("peer-independent-floor");
        DirBuilder::new().mode(0o700).create(&floor)?;
        let installed = Self {
            genesis,
            next,
            operator,
            intake,
            server,
            peer,
            anchor,
            authority,
            policy,
            config,
            directory,
            exchange: exchange.join(OFFER_FILE),
            pins,
            floor,
            enrollment,
            receipt: root.join("peer-confirmed.json"),
        };
        drop(installed.mount(PinMount::ProvisionIfAbsent)?);
        Ok(installed)
    }

    fn mount(&self, mode: PinMount) -> TestResult<InternalRecipient> {
        let owner = crate::attach_cmd::hosted::FileCheckpointOwner::open(
            &self.floor,
            self.enrollment.scope(),
            mode == PinMount::ProvisionIfAbsent,
            || true,
        )?;
        Ok(InternalRecipient::mount(
            &self.pins,
            self.enrollment.clone(),
            Arc::new(owner),
            mode,
        )?)
    }

    pub(super) fn recipient(&self) -> TestResult<InternalRecipient> {
        self.mount(PinMount::Existing)
    }

    pub(super) fn retained_stage(
        &self,
    ) -> TestResult<harw_protocol::onion_rollover::CandidateResponse> {
        let bytes = std::fs::read(self.pins.join("routes-v1.json"))?;
        let document: serde_json::Value = serde_json::from_slice(&bytes)?;
        Ok(serde_json::from_value(
            document
                .get("internal_stage")
                .ok_or("missing durable probe")?
                .clone(),
        )?)
    }

    fn load(
        &self,
        registry: Digest,
        path: Option<&Path>,
    ) -> Result<Option<AgentProbeTrial>, &'static str> {
        AgentProbeTrial::load_from(
            Some(&self.policy),
            registry,
            &self.intake,
            &self.genesis,
            &self.directory,
            path,
        )
    }

    pub(super) fn controller(&self) -> TestResult<(AgentProbeTrial, OnionServiceSpec)> {
        let mut trial = self
            .load(
                *self.policy.peer_registry_digest.as_bytes(),
                Some(&self.config),
            )?
            .ok_or("missing installed Agent controller")?;
        let mut primary = trial.primary_spec(&self.genesis)?;
        primary.config.limits = self.genesis.config.limits;
        trial.set_limits(primary.config.limits);
        Ok((trial, primary))
    }

    async fn wait_for(&self, ready: impl Fn(&HandoverState) -> bool) -> TestResult<HandoverState> {
        loop {
            match tokio::fs::read(&self.exchange).await {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
                Ok(bytes) => {
                    let state = HandoverState::from_wire(&bytes)?;
                    if ready(&state) {
                        return Ok(state);
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub(super) async fn offer(&self) -> TestResult<SignedOffer> {
        let state = timeout(PUBLICATION_BUDGET, self.wait_for(|_| true)).await??;
        assert!(state.decision.is_none());
        assert_eq!((state.progress.required, state.progress.staged), (1, 0));
        assert_eq!(state.progress.committed, 0);
        let mut recipient = self.recipient()?;
        let current = recipient.current()?;
        let staged = recipient.ingest(&state)?;
        assert!(staged.active() == current.active());
        assert!(staged.pending() == Some(&state.offer));
        let checkpoint = state.offer.offer.staged_checkpoint(self.anchor)?;
        assert_eq!(&staged.checkpoint().retained_bytes()[32..], &checkpoint);
        assert_eq!(state.offer.offer.candidate.generation, 2);
        // Only the recipient's independently authenticated offer can
        // supply a dynamically generated operator candidate.
        if self.operator.is_some() {
            self.next
                .set(state.offer.offer.candidate.locator.parse()?)
                .map_err(|_| "duplicate supervised generation")?;
        }
        assert!(state.offer.offer.candidate.locator == self.next()?.to_string());
        assert!(self.recipient().is_err());
        drop(recipient);
        assert!(self.recipient()?.current()?.checkpoint() == staged.checkpoint());
        Ok(state.offer)
    }

    pub(super) async fn decision(&self, offer: &SignedOffer) -> TestResult<HandoverState> {
        let state = timeout(RPC, self.wait_for(|state| state.decision.is_some())).await??;
        assert!(state.offer == *offer);
        assert_eq!((state.progress.staged, state.progress.committed), (1, 0));
        Ok(state)
    }

    pub(super) async fn confirmed(&self, ack: &CommittedAck) -> TestResult {
        let state = timeout(RPC, self.wait_for(|state| state.progress.committed == 1)).await??;
        let decision = state.decision.ok_or("missing committed Agent decision")?;
        assert!(
            CommittedAck::from_transition(&state.offer.offer, &decision.decision, self.anchor)?
                == *ack
        );
        assert!(
            AgentProbeTrial::retained_active(&self.directory)?
                == Some((self.anchor, ack.decision_digest))
        );
        Ok(())
    }

    pub(super) fn verify_reopen(&self) -> TestResult {
        let ack = CommittedAck::from_wire(&std::fs::read(&self.receipt)?)?;
        let id = ack.decision_digest;
        let committed = self.recipient()?.current()?;
        assert!(committed.active_record() == id);
        assert!(committed.active().locator() == self.next()?);
        assert!(!committed.is_recovering() && committed.pending().is_none());
        let mut config: serde_json::Value = serde_json::from_slice(&std::fs::read(&self.config)?)?;
        config["provision"] = false.into();
        config["retained_checkpoint"] = json!(checkpoint(self.anchor, id, id, 2, None));
        write_atomic(
            &self.config,
            &serde_json::to_vec(&config)?,
            AtomicWriteOptions::private(),
        )?;
        let (trial, spec) = self.controller()?;
        assert!(!trial.has_candidate());
        assert_eq!(spec.locator_generation.get(), 2);
        assert!(spec.config.expected_locator.as_ref() == Some(self.next()?));
        assert!(trial.journal.read_confirmation(ack.commitment()?)?.as_ref() == Some(&ack));
        Ok(())
    }
}

#[test]
fn installed_internal_controller_requires_exact_registry_and_retained_anchor() -> TestResult {
    let dir = private_root()?;
    let (gateway, _) = identity("fixture-gateway")?;
    let setup = Deployment::provision(&dir.path().canonicalize()?, &gateway)?;
    let registry = *setup.policy.peer_registry_digest.as_bytes();
    let mut stale = registry;
    stale[0] ^= 1;
    assert!(setup.load(stale, Some(&setup.config)).is_err());
    assert!(AgentProbeTrial::retained_active(&setup.directory)?.is_none());
    let (controller, spec) = setup.controller()?;
    assert_eq!(spec.locator_generation.get(), 1);
    assert!(controller.has_candidate());
    assert!(
        AgentProbeTrial::retained_active(&setup.directory)? == Some((setup.anchor, setup.anchor))
    );
    drop(controller);
    assert!(setup.load(registry, None).is_err());
    Ok(())
}

#[test]
fn a_supervised_controller_shows_its_single_recipient_as_not_observed() -> TestResult {
    let dir = private_root()?;
    let (gateway, _) = identity("fixture-gateway")?;
    let setup = Deployment::configure(&dir.path().canonicalize()?, &gateway, true)?;
    let (_controller, _) = setup.controller()?;
    let status = setup.operator.as_ref().ok_or("missing operator")?.status()?;
    let rows = status["recipients"].as_array().ok_or("unknown recipients")?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["state"], "not_observed");
    assert!(rows[0]["last_seen_ms"].is_null());
    assert!(!status["recipient_roster_digest"].is_null());
    assert!(!json!(rows).to_string().contains("internal-peer"));
    Ok(())
}

#[test]
fn a_retired_internal_identity_is_refused_before_its_storage_opens() -> TestResult {
    use crate::onion_rollover::retention::{self, Policy};

    let (gateway, _) = identity("fixture-gateway")?;
    for retired_candidate in [true, false] {
        let dir = private_root()?;
        let setup = Deployment::provision(&dir.path().canonicalize()?, &gateway)?;
        let first = setup
            .genesis
            .config
            .expected_locator
            .as_ref()
            .ok_or("missing genesis")?;
        let first = RouteVersion {
            generation: 1,
            locator: first.to_string(),
        };
        let next = RouteVersion {
            generation: 2,
            locator: setup.next()?.to_string(),
        };
        let (controller, _) = setup.controller()?;
        assert!(controller.has_candidate());
        let journal = controller.journal.directory();
        if retired_candidate {
            // A held key is still usable. Only an archived or deleted one is not.
            retention::hold(journal, setup.anchor, &first, [1; 32])?;
            controller.primary_spec(&setup.genesis)?;
            retention::begin(journal, setup.anchor, &next, [2; 32], Policy::Archive)?;
        } else {
            retention::begin(journal, setup.anchor, &first, [1; 32], Policy::Delete)?;
            assert!(controller.primary_spec(&setup.genesis).is_err());
        }
        drop(controller);
        let mut config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&setup.config)?)?;
        config["provision"] = false.into();
        config["retained_checkpoint"] = json!(checkpoint(
            setup.anchor,
            setup.anchor,
            setup.anchor,
            1,
            None
        ));
        write_atomic(
            &setup.config,
            &serde_json::to_vec(&config)?,
            AtomicWriteOptions::private(),
        )?;
        if retired_candidate {
            let (controller, _) = setup.controller()?;
            assert!(!controller.has_candidate());
        } else {
            assert_eq!(
                setup
                    .load(
                        *setup.policy.peer_registry_digest.as_bytes(),
                        Some(&setup.config)
                    )
                    .err(),
                Some("this Onion identity was retired and cannot be used again")
            );
        }
    }
    Ok(())
}
