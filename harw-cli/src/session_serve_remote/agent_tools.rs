//! Owner-local composition of the separate R18 read-only Onion publication.

use std::fs::File;
use std::io::Read as _;
use std::os::{fd::AsFd as _, unix::fs::MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use harw_authority::{WorkspaceRegistration, WorkspaceRegistry};
use harw_infra_client::{AuthHubClient, KeyRef};
use harw_node_listener::{AgentToolIntake, RegistryScan};
use harw_node_transport::{AuthHubNodeSigner, LocalNode, NodeIdentity, node_key_fingerprint};
use harw_onion::{AcceptedOnionStream, OnionServer, OnionServerConfig, OnionSupervisor};
use harw_session_host::{
    AgentCredential, ReadOnlyWorkspaceToolScope, SessionHost, ToolGrant, ToolHost,
    record::RecordStore,
};
use harw_session_ws::WsLimits;
use harw_types::{NodeId, SessionId, TenantId, WorkspaceId};
use serde::Deserialize;
use tokio::task::JoinHandle;

use super::PeerPolicyGate;
use crate::session_listener::{HubSign, NODE_IDENTITY_NAMESPACE, decode_hex, write_locator};
use crate::session_serve::private_dir;

const POLICY: &str = "r18-agent-tools.toml";
const PUBLICATION: &str = "r18-agent-tools-onion";
const MAX_POLICY_BYTES: u64 = 16 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// One private TOML document, with all node keys and scope selected by the owner.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentToolPolicy {
    listener_node: NodeId,
    listener_fingerprint_hex: String,
    agent_node: NodeId,
    agent_public_key_hex: String,
    agent_id: String,
    tenant: TenantId,
    session: SessionId,
    workspace: WorkspaceId,
    workspace_root: PathBuf,
    tools: Vec<String>,
}

/// One publication shares a revocation decision across its timer and all
/// connections. Restoring the file cannot reactivate a retired publication.
#[derive(Debug)]
struct PublishedPolicy {
    remote: PathBuf,
    digest: blake3::Hash,
    retired: AtomicBool,
}

impl PublishedPolicy {
    fn new(remote: &Path, text: &str) -> Self {
        Self {
            remote: remote.to_path_buf(),
            digest: blake3::hash(text.as_bytes()),
            retired: AtomicBool::new(false),
        }
    }

    fn current(&self) -> bool {
        if self.retired.load(Ordering::Acquire) {
            return false;
        }
        if !read_private_policy(&self.remote)
            .is_ok_and(|text| blake3::hash(text.as_bytes()) == self.digest)
        {
            self.retired.store(true, Ordering::Release);
        }
        !self.retired.load(Ordering::Acquire)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ConfiguredAgentTools {
    policy: Arc<PublishedPolicy>,
    human_onion: Option<PathBuf>,
    scope: ReadOnlyWorkspaceToolScope,
    workspace_root: PathBuf,
    local: LocalNode,
    local_fingerprint: [u8; 32],
    agent: NodeIdentity,
}

impl ConfiguredAgentTools {
    pub(crate) async fn load(
        remote: &Path,
        human_onion: Option<PathBuf>,
        client: AuthHubClient,
    ) -> Result<Self, String> {
        let text = read_private_policy(remote)?;
        let policy: AgentToolPolicy = toml::from_str(&text)
            .map_err(|_| format!("invalid {POLICY}"))?;
        if policy.agent_id.is_empty() || policy.agent_id.len() > 128
            || !policy.agent_id.bytes().all(|byte|
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            || policy.listener_node == policy.agent_node || policy.tools.is_empty()
            || policy.tools.len() > 2
            || !policy.tools.iter().all(|tool| matches!(tool.as_str(), "fs.read" | "fs.list"))
        {
            return Err("invalid agent tool scope".into());
        }
        let grant = ToolGrant::from_names(&policy.tools);
        if grant.len() != policy.tools.len() {
            return Err("duplicate agent tool grant".into());
        }
        let expected_local: [u8; 32] = decode_hex(&policy.listener_fingerprint_hex)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or("invalid agent listener key fingerprint")?;
        let agent_public_key = decode_hex(&policy.agent_public_key_hex)
            .ok_or("invalid workspace agent public key")?;
        let agent_fingerprint = node_key_fingerprint(&agent_public_key)
            .ok_or("invalid workspace agent public key")?;
        let key = KeyRef::latest(NODE_IDENTITY_NAMESPACE, policy.listener_node.as_str())
            .map_err(|_| "invalid agent listener AuthHub key reference")?;
        let public_key = client.public_key(&key).await
            .map_err(|_| "agent listener public key is unavailable")?
            .into_vec();
        let local_fingerprint = node_key_fingerprint(&public_key)
            .ok_or("invalid agent listener public key")?;
        if local_fingerprint != expected_local || local_fingerprint == agent_fingerprint {
            return Err("agent listener and agent pins must match their independent keys".into());
        }
        let signer = AuthHubNodeSigner::new(Arc::new(HubSign(client)), &policy.listener_node)
            .and_then(|signer| signer.with_self_check(public_key.clone()))
            .map_err(|_| "could not bind the agent listener AuthHub signer")?;
        let local = LocalNode::new(
            NodeIdentity {
                key_ref: format!("{NODE_IDENTITY_NAMESPACE}/{}", policy.listener_node.as_str()),
                node_id: policy.listener_node,
                public_key,
            },
            Arc::new(signer),
        );
        let agent = NodeIdentity {
            key_ref: String::new(),
            node_id: policy.agent_node.clone(),
            public_key: agent_public_key,
        };
        Ok(Self {
            policy: Arc::new(PublishedPolicy::new(remote, &text)),
            human_onion,
            scope: ReadOnlyWorkspaceToolScope {
                agent_id: policy.agent_id,
                node: policy.agent_node,
                key_fingerprint: agent_fingerprint,
                tenant: policy.tenant,
                session: policy.session,
                workspace: policy.workspace,
                grant_ceiling: grant,
            },
            workspace_root: policy.workspace_root,
            local,
            local_fingerprint,
            agent,
        })
    }

    pub(super) fn tool_host(&self, host_dir: &Path, gateway_workspace: &Path) -> Result<ToolHost, String> {
        let record = RecordStore::new(host_dir).load(&self.scope.session)
            .map_err(|_| "could not verify the configured hosted agent session")?
            .ok_or("the explicitly configured hosted agent session does not exist")?;
        if record.state.is_terminal()
            || record.tenant.as_ref() != Some(&self.scope.tenant)
            || record.workspace.as_deref() != Some(self.scope.workspace.as_str())
        {
            return Err("hosted agent session does not match the configured tenant and workspace".into());
        }
        let registry = WorkspaceRegistry::build(gateway_workspace, [WorkspaceRegistration {
            tenant: self.scope.tenant.clone(),
            workspace: self.scope.workspace.clone(),
            root: self.workspace_root.clone(),
        }]).map_err(|_| "configured agent workspace is outside the gateway workspace or unavailable")?;
        let policy = Arc::clone(&self.policy);
        let tool_host = ToolHost::read_only_workspace(self.scope.clone(), registry)
            .and_then(|host| host.with_workspace_policy(move || policy.current()))
            .map_err(|error| error.to_string())?;
        if !tool_host.sandbox_available() {
            return Err("the configured workspace tool sandbox is unavailable".into());
        }
        Ok(tool_host)
    }

    pub(super) async fn publish(
        &self,
        host: Arc<SessionHost>,
        human: &LocalNode,
        human_pins: &PeerPolicyGate,
        devices: &RegistryScan,
    ) -> Result<AgentToolsPublication, String> {
        let agent_nodes = [&self.scope.node, self.local.node_id()];
        let agent_keys = [self.scope.key_fingerprint, self.local_fingerprint];
        if !self.policy.current()
            || !human_pins.current()
            || !devices.rejected.is_empty()
            || agent_nodes.contains(&human.node_id())
            || node_key_fingerprint(&human.identity.public_key).is_none_or(|key| agent_keys.contains(&key))
            || human_pins.fingerprints.iter().any(|(node, key)|
                agent_nodes.iter().any(|agent| agent.as_str() == node.as_str()) || agent_keys.contains(key))
            || devices.records.iter().any(|record| agent_nodes.contains(&&record.node_id))
        {
            return Err("agent tool pins overlap the human listener, or owner policy is unavailable".into());
        }
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret).map_err(|_| "cannot issue a workspace agent credential")?;
        let credential = AgentCredential::new(blake3::hash(&secret).to_hex().to_string())
            .map_err(|_| "cannot issue a workspace agent credential")?;
        host.agents().enroll_uia(
            credential.clone(),
            &self.scope.agent_id,
            Some(self.scope.tenant.clone()),
            &self.scope.grant_ceiling,
        ).map_err(|error| error.to_string())?;
        host.bind_tool_agent(&self.scope.session, &self.scope.agent_id)
            .map_err(|error| error.to_string())?;
        let intake = Arc::new(AgentToolIntake::with_authhub_peer(
            self.local.clone(), self.agent.clone(), credential, host, WsLimits::default(),
        ).map_err(|error| error.to_string())?);

        let dir = self.policy.remote.join(PUBLICATION);
        private_dir(&dir)?;
        private_directory(&dir)?;
        let dir = dir.canonicalize().map_err(|_| "agent Onion directory is unavailable")?;
        if self.human_onion.as_ref().is_some_and(|human| {
            let human = human.canonicalize().unwrap_or_else(|_| human.clone());
            dir.starts_with(&human) || human.starts_with(&dir)
        }) {
            return Err("agent Onion state must be separate from human Onion state".into());
        }
        let state = dir.join("state");
        let cache = dir.join("cache");
        for path in [&state, &cache] {
            private_dir(path)?;
            private_directory(path)?;
        }
        crate::onion_identity::restore_if_missing(&dir)?;
        let mut config = OnionServerConfig::new(state, cache);
        config.expected_locator = crate::onion_identity::expected_locator(&dir)?;
        let ready = Arc::new(AtomicBool::new(false));
        let handler = {
            let intake = Arc::clone(&intake);
            let ready = Arc::clone(&ready);
            move |stream: AcceptedOnionStream| {
                let intake = Arc::clone(&intake);
                let ready = ready.load(Ordering::Acquire);
                async move {
                    if !ready {
                        return;
                    }
                    let (io, _) = stream.into_parts();
                    if let Err(error) = intake.serve(io, HANDSHAKE_TIMEOUT).await {
                        tracing::debug!(%error, "workspace agent Onion connection ended");
                    }
                }
            }
        };
        let server = OnionServer::launch_verified(config.clone(), |_| {}, handler.clone())
            .await.map_err(|error| format!("agent Onion publication: {error}"))?;
        write_locator(&dir.join("locator"), server.locator())?;
        crate::onion_identity::backup_now(&dir)?;
        if !self.policy.current() {
            return Err("workspace agent policy changed during publication".into());
        }
        ready.store(true, Ordering::Release);
        let supervisor = OnionSupervisor::start_verified(server, config, |_| {}, handler);
        let policy = Arc::clone(&self.policy);
        let active = Arc::clone(&intake);
        let task = tokio::spawn(async move {
            let _supervisor = supervisor;
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tick.tick().await;
                if !policy.current() {
                    active.retire();
                    tracing::warn!("workspace agent publication retired after owner policy changed");
                    return;
                }
            }
        });
        Ok(AgentToolsPublication { intake, task })
    }
}

pub(super) struct AgentToolsPublication {
    intake: Arc<AgentToolIntake>,
    task: JoinHandle<()>,
}

impl Drop for AgentToolsPublication {
    fn drop(&mut self) {
        self.intake.retire();
        self.task.abort();
    }
}

fn private_directory(path: &Path) -> Result<File, String> {
    let unavailable = || "private workspace agent directory unavailable".to_owned();
    let dir = File::from(harw_fsutil::open_dir_nofollow(path).map_err(|_| unavailable())?);
    harw_fsutil::ensure_owned_directory(&dir).map_err(|_| unavailable())?;
    if dir.metadata().map_err(|_| unavailable())?.mode() & 0o077 != 0 {
        return Err(unavailable());
    }
    Ok(dir)
}

fn read_private_policy(remote: &Path) -> Result<String, String> {
    let unavailable = || format!("read a bounded owner-private {POLICY} before enabling workspace agent tools");
    let dir = private_directory(remote)?;
    let name = Path::new(POLICY);
    let file = harw_fsutil::open_beneath(dir.as_fd(), name, harw_fsutil::OpenMode::read_only())
        .map_err(|_| unavailable())?;
    harw_fsutil::ensure_private_regular(&file).map_err(|_| unavailable())?;
    let before = file.metadata().map_err(|_| unavailable())?;
    if before.nlink() != 1 || before.len() > MAX_POLICY_BYTES {
        return Err(unavailable());
    }
    let mut text = String::new();
    (&file).take(MAX_POLICY_BYTES + 1).read_to_string(&mut text).map_err(|_| unavailable())?;
    let after = file.metadata().map_err(|_| unavailable())?;
    if text.len() as u64 != before.len() || before.len() != after.len() || after.nlink() != 1
        || before.ctime() != after.ctime() || before.ctime_nsec() != after.ctime_nsec()
        || !harw_fsutil::same_file_at(dir.as_fd(), name, &file).map_err(|_| unavailable())?
    {
        return Err(unavailable());
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[test]
    fn workspace_policy_withdrawal_survives_restore_before_tick() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        let path = dir.path().join(POLICY);
        let published = r#"tools = ["fs.read", "fs.list"]"#;
        for change in ["narrow", "remove", "expose"] {
            fs::write(&path, published)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            let monitor = Arc::new(PublishedPolicy::new(dir.path(), published));
            let connection = Arc::clone(&monitor);
            assert!(connection.current());
            match change {
                "narrow" => fs::write(&path, r#"tools = ["fs.list"]"#)?,
                "remove" => fs::remove_file(&path)?,
                _ => fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?,
            }
            assert!(!connection.current());
            fs::write(&path, published)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            assert!(!monitor.current());
            assert!(!connection.current());
        }
        Ok(())
    }
}
