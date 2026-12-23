//! Runtime-owned endpoint keys and separately provisioned peer enrollment.
use std::{
    io::Read as _,
    num::{NonZeroU32, NonZeroU64},
    path::{Path, PathBuf},
    sync::Arc,
};

use aws_lc_rs::signature::{KeyPair as _, ML_DSA_65_SIGNING, PqdsaKeyPair};
use harw_config::InfrastructureSection;
use harw_infra_client::{AuthHubClient, InfrastructureAvailability, KeyRef};
use harw_node_transport::{
    AuthHubNodeSigner, AuthHubSign, LocalNode, ML_DSA_65_SIGNATURE_LEN, NodeIdentity, NodeSigner,
    SignFuture, SignerError, TranscriptWrappedSigner, node_key_fingerprint,
};
use harw_onion::{
    OnionLocator, OnionServiceId,
    rotation::{LocatorGeneration, LocatorVersion},
};
use harw_protocol::{
    e2ee::{
        SealedControlPlane,
        child_info::{SEALED_CHILD_INFO_CHANNEL, SEALED_CHILD_INFO_OPERATION},
        context::{ControlFence, SealedControlContext},
        credential::{EndpointRole, MESSAGE_PUBLIC_KEY_BYTES},
    },
    internal_probe::runtime::{Permit, Policy},
    onion_rollover::{RolloverPlane, RouteScope, RouteVersion},
};
use harw_session_remote::{
    endpoint_credentials::{
        EndpointEnrollment, EndpointIssuerPin, EndpointScope, EndpointUse, SealedMessageSigner,
        VerifiedEndpointCredential,
    },
    internal_probe::InternalProbeTarget,
};
use harw_types::{ContentDigest, NodeId, SessionId};
use serde::Deserialize;
use zeroize::Zeroizing;

use super::super::{Deployment, Entry, Pin, directory, now_ms};
use super::pins;

pub(super) mod provision;

/// Raw ML-DSA-87 public key of the locator authority.
const LOCATOR_AUTHORITY_BYTES: usize = 2592;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    pub policy: Policy,
    pub provider: harw_config::ProviderToml,
    pub model: harw_config::ModelToml,
    pub directory: PathBuf,
    pub peer: Option<Peer>,
    pub outbound: Destination,
    pub issuer: String,
    pub issuer_version: NonZeroU32,
    pub deployment: String,
    pub tenant: String,
    pub workspace: String,
    pub runtime_instance: String,
    pub infrastructure: InfrastructureSection,
    pub grant_revision: NonZeroU64,
    pub policy_revision: NonZeroU64,
    pub valid_until_ms: NonZeroU64,
    pub context_id: ContentDigest,
    pub sender: Endpoint,
    pub recipient: Endpoint,
    /// Own journal of the owner's signed address changes. Without it the
    /// worker knows only the deployed address.
    #[serde(default)]
    pub rollover: Option<Rollover>,
    /// The node key is a seed this process received from its launcher. Such
    /// a worker reaches no AuthHub and publishes no inlet of its own.
    #[serde(default)]
    pub local_transport: bool,
}

/// Independently enrolled recipient role of this worker. Nothing here is
/// ever taken from an offer, a parent message or the environment.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rollover {
    pub scope: RouteScope,
    /// Enrolled root of the signed chain. Absent means the deployed address.
    #[serde(default)]
    pub genesis: Option<RouteVersion>,
    /// Reservation floor at enrollment. Absent means the root generation.
    #[serde(default)]
    pub genesis_high_water: Option<NonZeroU64>,
    pub authority_key: ContentDigest,
    pub journal_directory: PathBuf,
    pub checkpoint_directory: PathBuf,
    /// Only a fresh worker may create its journal and checkpoint.
    #[serde(default)]
    pub provision: bool,
}

impl Rollover {
    pub fn genesis(&self, outbound: &Destination) -> Option<LocatorVersion> {
        match &self.genesis {
            Some(genesis) => pins::version(genesis),
            None => outbound.version().map(|(_, version)| version),
        }
    }

    /// The enrolled reservation floor, never below the root generation.
    pub fn high_water(&self, genesis: LocatorGeneration) -> Option<LocatorGeneration> {
        let floor = match self.genesis_high_water {
            Some(floor) => LocatorGeneration::new(floor.get()).ok()?,
            None => genesis,
        };
        (floor >= genesis).then_some(floor)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Peer {
    pub identity: NodeId,
    pub key: ContentDigest,
    pub directory: PathBuf,
    pub publication: Destination,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Destination {
    pub service: String,
    pub locator: String,
    pub generation: NonZeroU64,
}

impl Destination {
    pub fn version(&self) -> Option<(OnionServiceId, LocatorVersion)> {
        let service = OnionServiceId::new(self.service.clone()).ok()?;
        let locator: OnionLocator = self.locator.parse().ok()?;
        let generation = LocatorGeneration::new(self.generation.get()).ok()?;
        Some((service, LocatorVersion::new(generation, locator)))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Endpoint {
    pub node: NodeId,
    pub transport_key: ContentDigest,
    credential: ContentDigest,
    signing_version: NonZeroU32,
    recipient_version: NonZeroU32,
    revision: NonZeroU64,
}

impl Settings {
    fn context(&self) -> Option<ContentDigest> {
        SealedControlContext {
            context_id: *self.context_id.as_bytes(),
            plane: SealedControlPlane::AgentInternal,
            deployment: &self.deployment,
            tenant: &self.tenant,
            workspace: &self.workspace,
            channel: SEALED_CHILD_INFO_CHANNEL,
            operation: SEALED_CHILD_INFO_OPERATION,
            sender_credential: self.sender.credential,
            recipient_credential: self.recipient.credential,
            sender_signing_version: self.sender.signing_version,
            recipient_kem_version: self.recipient.recipient_version,
            grant_revision: self.grant_revision,
            policy_revision: self.policy_revision,
            fence: ControlFence::Work {
                work_id: self.policy.work_id.as_str(),
                attempt: self.policy.attempt,
                owner_epoch: self.policy.owner_epoch,
            },
        }
        .commitment()
        .ok()
    }

    fn scope(&self) -> EndpointScope<'_> {
        EndpointScope {
            deployment: &self.deployment,
            tenant: &self.tenant,
            plane: SealedControlPlane::AgentInternal,
        }
    }

    /// The rollover role names exactly the two enrolled endpoints and the
    /// deployed service. The lookup grant alone is useless and refused.
    fn rollover_matches(&self) -> bool {
        let Some(rollover) = &self.rollover else {
            return !self.policy.grants.contains(&Permit::WorkerAddress);
        };
        let scope = &rollover.scope;
        let (Some((_, outbound)), Some(genesis)) =
            (self.outbound.version(), rollover.genesis(&self.outbound))
        else {
            return false;
        };
        scope.plane == RolloverPlane::Internal
            && scope.service == self.outbound.service
            && scope.node == self.recipient.node.as_str()
            && scope.transport_fingerprint == *self.recipient.transport_key.as_bytes()
            && scope.recipient_node == self.sender.node.as_str()
            && scope.recipient_fingerprint == *self.sender.transport_key.as_bytes()
            && scope.commitment().is_ok()
            && rollover.high_water(genesis.generation()).is_some()
            && outbound.generation() >= genesis.generation()
            && (outbound.generation() != genesis.generation()
                || outbound.locator() == genesis.locator())
    }

    /// A local node key excludes every role that needs the AuthHub.
    fn transport_matches(&self) -> bool {
        !self.local_transport
            || (self.infrastructure.auth_socket.is_none()
                && self.infrastructure.token_file.is_none()
                && self.peer.is_none())
    }

    pub(super) fn load(deployment: &mut Deployment) -> Option<(Self, ContentDigest)> {
        let Entry::Worker { settings } = deployment.entry() else {
            return None;
        };
        let path = deployment.pins.first()?.path.parent()?.join("worker.toml");
        let expected = *settings;
        let bytes = deployment.material(&path, expected).ok()?;
        let config: Self = toml::from_str(std::str::from_utf8(&bytes).ok()?).ok()?;
        let policy = &config.policy;
        if !policy.worker()
            || policy.valid_until_ms > config.valid_until_ms
            || policy.valid_until_ms > deployment.selection.valid_until_ms
            || config.sender.node == config.recipient.node
            || config.sender.transport_key == config.recipient.transport_key
            || config.sender.credential == config.recipient.credential
            || config.peer.as_ref().is_some_and(|peer| {
                peer.identity == config.sender.node
                    || peer.identity == config.recipient.node
                    || peer.key == config.sender.transport_key
                    || peer.key == config.recipient.transport_key
                    || peer.publication.service == config.outbound.service
                    || peer.publication.locator == config.outbound.locator
            })
            || config.runtime_instance.is_empty()
            || config.runtime_instance.len() > 256
            || !config.rollover_matches()
            || !config.transport_matches()
            || (config.local_transport && !provision::received())
        {
            return None;
        }
        let scope = policy.bind(config.context()?)?;
        Some((config, scope))
    }
}

pub(super) struct Hub(AuthHubClient);

impl AuthHubSign for Hub {
    fn sign_with_key<'a>(
        &'a self,
        namespace: &'a str,
        id: &'a str,
        message: Vec<u8>,
    ) -> SignFuture<'a> {
        Box::pin(async move {
            let key = KeyRef::latest(namespace, id)
                .map_err(|_| SignerError::new("invalid worker key"))?;
            self.0
                .sign(&key, &message)
                .await
                .map_err(|_| SignerError::new("worker signer unavailable"))
        })
    }
}

impl Hub {
    pub(super) async fn identity(
        &self,
        node: &NodeId,
        expected: ContentDigest,
    ) -> Option<NodeIdentity> {
        let namespace = AuthHubNodeSigner::service_key_namespace();
        let key = KeyRef::latest(namespace, node.as_str()).ok()?;
        let public_key = self.0.public_key(&key).await.ok()?.into_vec();
        if node_key_fingerprint(&public_key)? != *expected.as_bytes() {
            return None;
        }
        Some(NodeIdentity {
            node_id: node.clone(),
            public_key,
            key_ref: format!("{namespace}/{}", node.as_str()),
        })
    }
}

/// Node key of a provisioned worker. It lives only in this process and signs
/// the same service transcript as an AuthHub key.
struct SeedSigner(PqdsaKeyPair);

impl NodeSigner for SeedSigner {
    fn sign<'a>(&'a self, payload: &'a [u8]) -> SignFuture<'a> {
        let mut signature = vec![0; ML_DSA_65_SIGNATURE_LEN];
        let result = self.0.sign(payload, &mut signature).map(|size| {
            signature.truncate(size);
            signature
        });
        Box::pin(std::future::ready(
            result.map_err(|_| SignerError::new("worker signature failed")),
        ))
    }
}

enum Transport {
    Hub(Arc<Hub>),
    Local(NodeIdentity, Arc<dyn NodeSigner>),
}

impl Transport {
    /// The seed has to be the enrolled node key and must not double as the
    /// key that signs messages.
    fn local(
        seed: &[u8; 32],
        node: &NodeId,
        expected: ContentDigest,
        message_key: &[u8],
    ) -> Option<Self> {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, seed).ok()?;
        let public_key = key.public_key().as_ref().to_vec();
        if node_key_fingerprint(&public_key)? != *expected.as_bytes() || public_key == message_key {
            return None;
        }
        let identity = NodeIdentity {
            node_id: node.clone(),
            public_key,
            key_ref: "provisioned-worker".to_owned(),
        };
        let signer = Arc::new(TranscriptWrappedSigner::for_service(SeedSigner(key)));
        Some(Self::Local(identity, signer))
    }
}

/// Read exactly one 32-byte seed and keep its file pinned.
fn private_seed(deployment: &mut Deployment, path: &Path) -> Option<Zeroizing<[u8; 32]>> {
    let (pin, mut file) = Pin::open(path)?;
    if pin.revision.2 != 32 {
        return None;
    }
    let mut seed = Zeroizing::new([0u8; 32]);
    file.read_exact(&mut *seed).ok()?;
    deployment.pins.push(pin);
    Some(seed)
}

pub(super) struct Credentials {
    issuer: [u8; MESSAGE_PUBLIC_KEY_BYTES],
    sender: Vec<u8>,
    recipient: Vec<u8>,
    pub signer: SealedMessageSigner,
    pub owner_transport: Vec<u8>,
    /// Pinned key for signed address records, only with a rollover role.
    pub locator_authority: Option<Vec<u8>>,
    transport: Transport,
}

/// The locator authority is its own key. It is never the owner's transport key.
fn locator_key(rollover: &Rollover, key: Vec<u8>, transport: &[u8]) -> Option<Vec<u8>> {
    (key.len() == LOCATOR_AUTHORITY_BYTES
        && ContentDigest::of(&key) == rollover.authority_key
        && key != transport)
        .then_some(key)
}

impl Credentials {
    pub(super) fn load(deployment: &mut Deployment, config: &Settings) -> Option<Self> {
        let root = deployment.pins.first()?.path.parent()?.to_owned();
        let mut read = |file: &str, max| {
            let (pin, bytes) = Pin::read(&root.join(file), max)?;
            deployment.pins.push(pin);
            Some(bytes)
        };
        let issuer = read("issuer.pub", MESSAGE_PUBLIC_KEY_BYTES as u64)?
            .try_into()
            .ok()?;
        let sender = read("sender.credential", 8192)?;
        let recipient = read("recipient.credential", 8192)?;
        let owner_transport = read("route-transport.pub", 1952)?;
        if node_key_fingerprint(&owner_transport)? != *config.recipient.transport_key.as_bytes() {
            return None;
        }
        let locator_authority = match &config.rollover {
            Some(rollover) => {
                let key = read("locator-authority.pub", LOCATOR_AUTHORITY_BYTES as u64)?;
                Some(locator_key(rollover, key, &owner_transport)?)
            }
            None => None,
        };
        let seed = private_seed(deployment, &root.join("sender-signing.seed"))?;
        let signer = SealedMessageSigner::from_seed(config.sender.signing_version, &seed).ok()?;
        let transport = if config.local_transport {
            Transport::local(
                &private_seed(deployment, &root.join("transport.seed"))?,
                &config.sender.node,
                config.sender.transport_key,
                signer.public_key(),
            )?
        } else {
            if let Some(token) = &config.infrastructure.token_file {
                let (pin, _) = Pin::open(token)?;
                deployment.pins.push(pin);
            }
            let hub = InfrastructureAvailability::from_config(
                &crate::infrastructure::client_config(&config.infrastructure),
            )
            .ok()?
            .auth?;
            Transport::Hub(Arc::new(Hub(hub)))
        };
        let keys = Self {
            issuer,
            sender,
            recipient,
            signer,
            owner_transport,
            locator_authority,
            transport,
        };
        let (local, remote) = keys.resolve(config, now_ms()?)?;
        if local.credential().signing_public_key.as_slice() != keys.signer.public_key()
            || local.valid_until_ms() < config.policy.valid_until_ms.get()
            || remote.valid_until_ms() < config.policy.valid_until_ms.get()
            || !deployment.current()
        {
            return None;
        }
        Some(keys)
    }

    pub(super) fn resolve(
        &self,
        config: &Settings,
        now: u64,
    ) -> Option<(
        VerifiedEndpointCredential<'_>,
        VerifiedEndpointCredential<'_>,
    )> {
        let issuer = EndpointIssuerPin::from_public_key(
            config.scope(),
            &config.issuer,
            config.issuer_version,
            &self.issuer,
        )
        .ok()?;
        let policy = &config.policy;
        let runtime = EndpointRole::Runtime {
            instance: config.runtime_instance.clone(),
            work_id: policy.work_id.as_str().to_owned(),
            attempt: policy.attempt.get(),
            owner_epoch: policy.owner_epoch.get(),
        };
        let owner = EndpointRole::Owner {
            epoch: policy.owner_epoch.get(),
        };
        let verify =
            |endpoint: &Endpoint, logical: &SessionId, role: &EndpointRole, sender: bool| {
                let wire = if sender {
                    &self.sender
                } else {
                    &self.recipient
                };
                issuer
                    .verify(
                        wire,
                        &EndpointEnrollment {
                            scope: config.scope(),
                            credential_digest: endpoint.credential,
                            logical_id: logical.as_str(),
                            node_id: &endpoint.node,
                            transport_fingerprint: *endpoint.transport_key.as_bytes(),
                            role,
                            recipient_version: endpoint.recipient_version,
                            signing_version: endpoint.signing_version,
                            enrollment_revision: endpoint.revision.get(),
                            policy_revision: config.policy_revision.get(),
                            valid_until_ms: config.valid_until_ms.get(),
                        },
                        EndpointUse::Direct,
                        now,
                    )
                    .ok()
            };
        Some((
            verify(&config.sender, &policy.child, &runtime, true)?,
            verify(&config.recipient, &policy.parent, &owner, false)?,
        ))
    }

    pub(super) async fn local(&self, config: &Settings) -> Option<LocalNode> {
        let hub = match &self.transport {
            Transport::Hub(hub) => hub,
            Transport::Local(identity, signer) => {
                return Some(LocalNode::new(identity.clone(), signer.clone()));
            }
        };
        let id = hub
            .identity(&config.sender.node, config.sender.transport_key)
            .await?;
        let signer = AuthHubNodeSigner::for_service(hub.clone(), &id.node_id)
            .and_then(|signer| signer.with_self_check(id.public_key.clone()))
            .ok()?;
        Some(LocalNode::new(id, Arc::new(signer)))
    }

    /// The AuthHub that holds further service keys. A worker with a local
    /// node key has none.
    #[cfg(feature = "eop-agent-peer")]
    pub(super) fn hub(&self) -> Option<&Arc<Hub>> {
        match &self.transport {
            Transport::Hub(hub) => Some(hub),
            Transport::Local(..) => None,
        }
    }

    /// The enrolled owner at the one address chosen for this launch. Service,
    /// node and key always stay the deployed ones.
    pub(super) fn target(
        &self,
        config: &Settings,
        version: LocatorVersion,
    ) -> Option<InternalProbeTarget> {
        let (service, _) = config.outbound.version()?;
        InternalProbeTarget::new(
            service,
            version,
            config.recipient.node.clone(),
            self.owner_transport.clone(),
        )
        .ok()
    }
}

pub(super) fn stores(root: &Path) -> Option<[(u64, u64); 3]> {
    let ids = [
        directory(root)?,
        directory(&root.join("state"))?,
        directory(&root.join("cache"))?,
    ];
    (ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2]).then_some(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const A: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
    const B: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";

    /// A complete worker manifest without a rollover role.
    fn manifest() -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        let digest = |text: &str| ContentDigest::of(text.as_bytes()).to_string();
        let endpoint = |name: &str| {
            serde_json::json!({
                "node": name,
                "transport_key": digest(&format!("{name} transport")),
                "credential": digest(&format!("{name} credential")),
                "signing_version": 1, "recipient_version": 1, "revision": 1,
            })
        };
        Ok(serde_json::json!({
            "policy": {
                "revision": 1,
                "context": digest("context"),
                "lease_commitment": digest("lease"),
                "root": "root", "child": "child", "parent": "parent",
                "work_id": "work", "attempt": 1, "owner_epoch": 1,
                "valid_until_ms": 9_000,
                "grants": [
                    {
                        "permit": "start_worker", "profile": "agent-outbound",
                        "agent": "worker@1", "artifact": digest("worker"),
                        "task": digest("task"), "max_tokens": 1, "max_seconds": 1,
                    },
                    {"permit": "reconcile", "subject": 1},
                    {"permit": "worker_result"},
                ],
            },
            "provider": {
                "name": "local", "api": "chat_completions",
                "base_url": "https://localhost.invalid/v1",
            },
            "model": {"id": "model", "provider": "local"},
            "directory": "/private/worker",
            "outbound": {"service": "agents", "locator": B, "generation": 3},
            "issuer": "issuer", "issuer_version": 1,
            "deployment": "deployment", "tenant": "tenant", "workspace": "workspace",
            "runtime_instance": "runtime",
            "infrastructure": {},
            "grant_revision": 1, "policy_revision": 1, "valid_until_ms": 9_000,
            "context_id": digest("id"),
            "sender": endpoint("worker"),
            "recipient": endpoint("owner"),
        }))
    }

    fn with_rollover(
        change: impl FnOnce(&mut serde_json::Value),
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let bytes = |text: &str| ContentDigest::of(text.as_bytes()).as_bytes().to_vec();
        let mut value = manifest()?;
        value["rollover"] = serde_json::json!({
            "scope": {
                "deployment": "deployment", "service": "agents", "plane": "internal",
                "node": "owner", "transport_fingerprint": bytes("owner transport"),
                "tenant": "tenant", "recipient_node": "worker",
                "recipient_fingerprint": bytes("worker transport"),
                "enrollment_revision": 1, "policy_revision": 1,
                "authority_id": "locator-authority", "authority_version": 1,
            },
            "genesis": {"generation": 1, "locator": A},
            "authority_key": ContentDigest::of(b"authority").to_string(),
            "journal_directory": "/private/pins/journal",
            "checkpoint_directory": "/private/floor",
        });
        let grants = value["policy"]["grants"]
            .as_array_mut()
            .ok_or("grants are no list")?;
        grants.push(serde_json::json!({"permit": "worker_address"}));
        change(&mut value);
        // The real manifest is TOML, so the role must survive that format.
        let settings: Settings = toml::from_str(&toml::to_string(&value)?)?;
        Ok(settings.rollover_matches())
    }

    #[test]
    fn settings_without_a_rollover_role_still_parse_and_refuse_the_lone_grant() -> TestResult {
        let mut value = manifest()?;
        let settings: Settings = toml::from_str(&toml::to_string(&value)?)?;
        assert!(settings.rollover.is_none() && settings.policy.worker());
        assert!(settings.rollover_matches());
        value["policy"]["grants"]
            .as_array_mut()
            .ok_or("grants are no list")?
            .push(serde_json::json!({"permit": "worker_address"}));
        let settings: Settings = toml::from_str(&toml::to_string(&value)?)?;
        assert!(settings.policy.worker() && !settings.rollover_matches());
        Ok(())
    }

    #[test]
    fn a_local_node_key_excludes_the_auth_hub_and_an_own_inlet() -> TestResult {
        let parse = |change: &dyn Fn(&mut serde_json::Value)| {
            let mut value = manifest()?;
            change(&mut value);
            let settings: Settings = toml::from_str(&toml::to_string(&value)?)?;
            Ok::<_, Box<dyn std::error::Error>>(settings)
        };
        // Existing manifests keep their AuthHub.
        let settings = parse(&|value: &mut serde_json::Value| {
            value["infrastructure"] = serde_json::json!({"auth_socket": "/run/hub.sock"});
        })?;
        assert!(!settings.local_transport && settings.transport_matches());

        let local = |value: &mut serde_json::Value| value["local_transport"] = true.into();
        assert!(parse(&local)?.transport_matches());
        for (field, foreign) in [
            (
                "infrastructure",
                serde_json::json!({"auth_socket": "/run/hub.sock"}),
            ),
            (
                "infrastructure",
                serde_json::json!({"token_file": "/run/token"}),
            ),
            (
                "peer",
                serde_json::json!({
                    "identity": "peer", "key": ContentDigest::of(b"peer").to_string(),
                    "directory": "/private/peer",
                    "publication": {"service": "peer", "locator": A, "generation": 1},
                }),
            ),
        ] {
            let settings = parse(&|value: &mut serde_json::Value| {
                local(value);
                value[field] = foreign.clone();
            })?;
            assert!(!settings.transport_matches(), "{field}");
        }
        // Nothing was provisioned to this process.
        assert!(!provision::received());
        Ok(())
    }

    #[tokio::test]
    async fn only_the_enrolled_seed_signs_the_service_transcript() -> TestResult {
        let seed = [7_u8; 32];
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &seed).map_err(|_| "key")?;
        let public = key.public_key().as_ref().to_vec();
        let (node, enrolled) = (NodeId::from_str("worker"), ContentDigest::of(&public));
        assert!(Transport::local(&[8; 32], &node, enrolled, &[]).is_none());
        assert!(Transport::local(&seed, &node, enrolled, &public).is_none());
        let Some(Transport::Local(identity, signer)) =
            Transport::local(&seed, &node, enrolled, &[])
        else {
            return Err("transport".into());
        };
        assert_eq!(identity.public_key, public);
        assert_eq!(identity.node_id, node);
        // Anything but a transport transcript is refused.
        assert!(signer.sign(b"foreign payload").await.is_err());
        Ok(())
    }

    #[test]
    fn a_rollover_role_names_exactly_the_enrolled_endpoints() -> TestResult {
        assert!(with_rollover(|_| {})?);
        // Without the grant the worker still settles before and after a job.
        assert!(with_rollover(|value| {
            if let Some(grants) = value["policy"]["grants"].as_array_mut() {
                grants.pop();
            }
        })?);
        for (field, foreign) in [
            ("plane", serde_json::json!("client")),
            ("service", serde_json::json!("other")),
            ("node", serde_json::json!("other")),
            ("transport_fingerprint", serde_json::json!(vec![7_u8; 32])),
            ("recipient_node", serde_json::json!("other")),
            ("recipient_fingerprint", serde_json::json!(vec![7_u8; 32])),
            ("enrollment_revision", serde_json::json!(0)),
        ] {
            assert!(
                !with_rollover(|value| value["rollover"]["scope"][field] = foreign)?,
                "{field}"
            );
        }
        Ok(())
    }

    #[test]
    fn the_enrolled_root_is_never_newer_than_the_deployed_address() -> TestResult {
        let genesis = |generation: u64, locator: &str| {
            let root = serde_json::json!({"generation": generation, "locator": locator});
            with_rollover(|value| value["rollover"]["genesis"] = root)
        };
        assert!(genesis(3, B)?);
        assert!(!genesis(3, A)?);
        assert!(!genesis(4, B)?);
        assert!(!genesis(0, A)?);
        assert!(!genesis(1, "not-an-onion.invalid:443")?);
        let floor = |value: u64| {
            with_rollover(|all| all["rollover"]["genesis_high_water"] = serde_json::json!(value))
        };
        assert!(floor(1)? && floor(2)?);
        assert!(!with_rollover(|value| {
            value["rollover"]["genesis"] = serde_json::json!({"generation": 3, "locator": B});
            value["rollover"]["genesis_high_water"] = serde_json::json!(2);
        })?);
        // An absent root is the deployed address itself.
        assert!(with_rollover(|value| {
            if let Some(rollover) = value["rollover"].as_object_mut() {
                rollover.remove("genesis");
            }
        })?);
        Ok(())
    }

    #[test]
    fn the_locator_key_is_the_pinned_one_and_no_transport_key() -> TestResult {
        let key = vec![5; LOCATOR_AUTHORITY_BYTES];
        let mut value = manifest()?;
        value["rollover"] = serde_json::json!({
            "scope": {
                "deployment": "d", "service": "agents", "plane": "internal", "node": "owner",
                "transport_fingerprint": vec![1_u8; 32], "tenant": "t", "recipient_node": "worker",
                "recipient_fingerprint": vec![2_u8; 32], "enrollment_revision": 1,
                "policy_revision": 1, "authority_id": "a", "authority_version": 1,
            },
            "authority_key": ContentDigest::of(&key).to_string(),
            "journal_directory": "/a", "checkpoint_directory": "/b",
        });
        let settings: Settings = toml::from_str(&toml::to_string(&value)?)?;
        let rollover = settings.rollover.ok_or("rollover")?;
        assert!(!rollover.provision);
        assert!(locator_key(&rollover, key.clone(), &[1; 1952]).is_some());
        assert!(locator_key(&rollover, key.clone(), &key).is_none());
        let mut other = key.clone();
        other[0] ^= 1;
        assert!(locator_key(&rollover, other, &[1; 1952]).is_none());
        assert!(locator_key(&rollover, key[1..].to_vec(), &[1; 1952]).is_none());
        Ok(())
    }
}
