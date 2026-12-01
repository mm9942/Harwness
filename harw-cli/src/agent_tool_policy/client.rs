//! CLI use of the same pinned internal probe and bound readonly ToolPort.

use std::io::Read;
use std::num::NonZeroU64;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use harw_infra_client::KeyRef;
use harw_node_transport::{AuthHubNodeSigner, LocalNode, NodeIdentity};
use harw_onion::rotation::{LocatorGeneration, LocatorVersion};
use harw_onion::{OnionClient, OnionClientConfig, OnionLocator, OnionServiceId};
use harw_protocol::session_port::ToolPort;
use harw_protocol::session_wire::ToolCallParams;
use harw_session_remote::ConnectCancellation;
use harw_session_remote::agent_tools::AgentToolConnection;
use harw_session_remote::internal::{InternalConnector, InternalProfile};
use harw_tool_remote::{ScopedToolClient, ScopedToolTarget};
use harw_types::{ContentDigest, NodeId, SessionId, TenantId, ToolCallId, TurnId, WorkspaceId};
use serde::Deserialize;
use zeroize::Zeroizing;

use super::{RuntimeBinding, RuntimeInstanceId, owner_directory};
use crate::cli::AgentToolRemoteArgs;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerProfile {
    version: u8,
    service: String,
    locator: String,
    locator_generation: u64,
    node: NodeId,
    public_key_hex: String,
    revision: u64,
}

pub(super) fn run(
    home: &Path,
    args: AgentToolRemoteArgs,
    operation: Option<(&str, String)>,
) -> Result<(), String> {
    let profile = harw_home::active_profile_name(home);
    let remote = crate::session_serve_remote::remote_state_dir_for_profile(home, &profile)?;
    let _private = owner_directory(&remote)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let local = service_identity(home, &profile, &args.caller_node).await?;
        let target = read_target(&args.internal_profile)?;
        let proof = read_proof(&args.runtime_proof)?;
        let tenant = TenantId::try_from_str(&args.tenant).map_err(|error| error.to_string())?;
        let session = SessionId::try_from_str(&args.session).map_err(|error| error.to_string())?;
        let workspace =
            WorkspaceId::try_from_str(&args.workspace).map_err(|error| error.to_string())?;
        let caller_runtime = RuntimeBinding::StandaloneSession {
            instance: RuntimeInstanceId::parse(&args.runtime_instance)
                .map_err(|error| error.to_string())?,
        };
        let scope =
            harw_protocol::agent_tools::digest(&(&tenant, &session, &workspace, &caller_runtime))
                .map_err(|_| "invalid selected readonly scope")?;
        let tor_root = remote.join("agent-tools-tor-client");
        let state = tor_root.join("state");
        let cache = tor_root.join("cache");
        for path in [&tor_root, &state, &cache] {
            crate::session_serve::private_dir(path)?;
        }
        let client = OnionClient::launch(&OnionClientConfig::new(state, cache))
            .map_err(|error| error.to_string())?;
        let key = ContentDigest::of(&local.identity.public_key);
        let caller = local.node_id().clone();
        let connector = InternalConnector::new(local, Arc::new(client));
        let cancel = ConnectCancellation::new();
        let wire = connector
            .connect(&target, scope.as_bytes(), Duration::from_secs(30), &cancel)
            .await
            .map_err(|error| error.to_string())?;
        let port = Arc::new(
            AgentToolConnection::connect(wire, &proof, &cancel)
                .await
                .map_err(|error| error.to_string())?,
        );
        drop(proof);
        let target = ScopedToolTarget {
            node: port.node().clone(),
            node_key: port.node_key(),
            caller,
            caller_key: key,
            runtime: caller_runtime,
            tenant,
            session: session.clone(),
            workspace,
            host_epoch: port.host_epoch(),
            publication: Some(port.publication().clone()),
        };
        let bound = ScopedToolClient::connect(port, &target)
            .await
            .map_err(|error| error.to_string())?;
        match operation {
            Some((name, path)) => {
                let result = bound
                    .call_tool(ToolCallParams {
                        session_id: session,
                        turn_id: TurnId::new(),
                        call_id: ToolCallId::new(),
                        tool_name: name.into(),
                        arguments: serde_json::json!({"path":path}),
                        parent_call_id: None,
                    })
                    .await
                    .map_err(|error| error.to_string())?;
                println!(
                    "{}",
                    serde_json::to_string(&result).map_err(|error| error.to_string())?
                );
                result
                    .result
                    .is_success()
                    .then_some(())
                    .ok_or_else(|| "remote readonly tool failed".into())
            }
            None => {
                println!(
                    "{}",
                    serde_json::to_string(bound.catalog().map_err(|error| error.to_string())?)
                        .map_err(|error| error.to_string())?
                );
                Ok(())
            }
        }
    })
}

async fn service_identity(home: &Path, profile: &str, node: &str) -> Result<LocalNode, String> {
    let node = NodeId::try_from_str(node).map_err(|error| error.to_string())?;
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let config = crate::attach_cmd::load_node_config(home, profile, &cwd)?;
    if config.harness.session_listener.node_id.as_deref() == Some(node.as_str()) {
        return Err("choose an independently enrolled agent service node, distinct from the ordinary client node".into());
    }
    let infrastructure = config
        .infrastructure
        .as_ref()
        .ok_or("internal agent service identity requires AuthHub configuration")?;
    let client = crate::secret_store::authhub_client(infrastructure)?;
    let namespace = AuthHubNodeSigner::service_key_namespace();
    let key = KeyRef::latest(namespace, node.as_str())
        .map_err(|_| "invalid agent service identity reference")?;
    let public_key = client
        .public_key(&key)
        .await
        .map_err(|_| "agent service public key unavailable from AuthHub")?
        .into_vec();
    let signer =
        AuthHubNodeSigner::for_service(Arc::new(crate::session_listener::HubSign(client)), &node)
            .and_then(|signer| signer.with_self_check(public_key.clone()))
            .map_err(|error| error.to_string())?;
    Ok(LocalNode::new(
        NodeIdentity {
            node_id: node,
            key_ref: signer.key().to_string(),
            public_key,
        },
        Arc::new(signer),
    ))
}

fn private_input(path: &Path, cap: usize) -> Result<Zeroizing<Vec<u8>>, String> {
    use std::os::{fd::AsFd, unix::fs::MetadataExt};
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir = owner_directory(parent)?;
    let name = path
        .file_name()
        .ok_or("private agent input needs one file name")?;
    let file = harw_fsutil::open_beneath(
        dir.as_fd(),
        Path::new(name),
        harw_fsutil::OpenMode::read_only(),
    )
    .map_err(|_| "private agent input is unavailable")?;
    harw_fsutil::ensure_private_regular(&file)
        .map_err(|_| "agent input must be a private regular file")?;
    let metadata = file
        .metadata()
        .map_err(|_| "private agent input is unavailable")?;
    if metadata.nlink() != 1 || metadata.len() > cap as u64 {
        return Err("private agent input has invalid size or multiple hard links".into());
    }
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(cap as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "private agent input could not be read")?;
    if bytes.len() as u64 != metadata.len() {
        return Err("private agent input changed while reading".into());
    }
    Ok(bytes)
}

fn read_proof(path: &Path) -> Result<Zeroizing<[u8; 32]>, String> {
    let bytes = private_input(path, 32)?;
    <[u8; 32]>::try_from(bytes.as_slice())
        .map(Zeroizing::new)
        .map_err(|_| "runtime proof must contain exactly 32 private bytes".into())
}

fn read_target(path: &Path) -> Result<InternalProfile, String> {
    let bytes = private_input(path, 8192)?;
    let profile: PeerProfile =
        serde_json::from_slice(&bytes).map_err(|_| "invalid internal agent target profile")?;
    if profile.version != 1 {
        return Err("unsupported internal agent target profile".into());
    }
    let service = OnionServiceId::new(profile.service).map_err(|_| "invalid target service ID")?;
    let locator: OnionLocator = profile
        .locator
        .parse()
        .map_err(|_| "invalid internal v3 Onion locator")?;
    let generation = LocatorGeneration::new(profile.locator_generation)
        .map_err(|_| "invalid locator generation")?;
    let revision = NonZeroU64::new(profile.revision).ok_or("invalid internal profile revision")?;
    let key = crate::session_listener::decode_hex(&profile.public_key_hex)
        .ok_or("invalid internal peer key encoding")?;
    InternalProfile::new(
        service,
        LocatorVersion::new(generation, locator),
        profile.node,
        key,
        revision,
    )
    .map_err(|error| error.to_string())
}
