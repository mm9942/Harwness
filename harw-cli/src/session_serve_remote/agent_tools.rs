//! Owner-local composition of the separate R18 read-only Onion publication.

use std::fs::File;
use std::io::Read as _;
use std::os::{fd::AsFd as _, unix::fs::MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use harw_authority::{WorkspaceRegistration, WorkspaceRegistry};
use harw_infra_client::{AuthHubClient, KeyRef};
use harw_node_listener::{AgentToolIntake, RegistryScan};
use harw_node_transport::{AuthHubNodeSigner, LocalNode, NodeIdentity, node_key_fingerprint};
use harw_onion::rotation::LocatorGeneration;
use harw_onion::{
    AcceptedOnionStream, OnionLocator, OnionPlane, OnionServer, OnionServerConfig, OnionServiceId,
    OnionServiceManager, OnionServiceSpec,
};
use harw_session_host::{
    AgentCredential, ReadOnlyWorkspaceToolScope, SessionHost, ToolGrant, ToolHost,
    record::RecordStore,
};
use harw_session_ws::WsLimits;
use harw_types::{NodeId, SessionId, TenantId, WorkspaceId};
use serde::Deserialize;
use tokio::task::JoinHandle;

use super::PeerPolicyGate;
use crate::onion_identity::{self, client, sealed::Authority, workspace};
use crate::onion_internal::{DUAL_LIMITS, MANAGED_CLIENT_LIMIT};
use crate::session_listener::{
    HubSign, NODE_IDENTITY_NAMESPACE, ONION_STARTUP_TIMEOUT, decode_hex, write_locator,
};
use crate::session_serve::private_dir;

const POLICY: &str = "r18-agent-tools.toml";
const LEGACY_PUBLICATION: &str = "r18-agent-tools-onion";
const WORKSPACE_PUBLICATION: &str = "r18-workspace-onion";
const MAX_POLICY_BYTES: u64 = 16 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// One private TOML document, with all node keys and scope selected by the owner.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentToolPolicy {
    service_nickname: Option<String>,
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

/// Existing standalone installations keep their Arti nickname and backup.
/// The separate workspace is an explicit choice with its own identity.
#[derive(Clone, Debug)]
enum Publication {
    Legacy,
    Workspace { chat: Option<PathBuf> },
}

impl Publication {
    fn select(nickname: Option<&str>, chat: Option<PathBuf>) -> Result<Self, String> {
        match (nickname, chat) {
            (None, None) => Ok(Self::Legacy),
            (Some(workspace::NICKNAME), chat) => Ok(Self::Workspace { chat }),
            (None, Some(_)) => Err(
                "parallel chat and R18 tools require service_nickname = \"harw-workspace\" in r18-agent-tools.toml".into(),
            ),
            _ => Err("invalid R18 workspace service_nickname".into()),
        }
    }

    fn lock_directory(&self, remote: &Path) -> Result<(PathBuf, Arc<File>), String> {
        let remote = remote
            .canonicalize()
            .map_err(|_| "agent Onion directory is unavailable")?;
        let dir = remote.join(match self {
            Self::Legacy => LEGACY_PUBLICATION,
            Self::Workspace { .. } => WORKSPACE_PUBLICATION,
        });
        if let Self::Workspace { chat: Some(chat) } = self {
            // The chat directory may not exist on first start. Resolve the
            // longest existing prefix so a symlinked parent cannot alias us.
            let unavailable = "could not verify human Onion storage";
            let mut prefix = chat.as_path();
            loop {
                match prefix.symlink_metadata() {
                    Ok(_) => break,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        prefix = prefix.parent().ok_or(unavailable)?;
                    }
                    Err(_) => return Err(unavailable.into()),
                }
            }
            let chat = prefix
                .canonicalize()
                .map_err(|_| unavailable)?
                .join(chat.strip_prefix(prefix).map_err(|_| unavailable)?);
            let chat_backup = onion_identity::backup_dir(&chat);
            let backup = onion_identity::backup_dir(&dir);
            if [&dir, &backup].into_iter().any(|path| {
                [&chat, &chat_backup]
                    .into_iter()
                    .any(|other| path.starts_with(other) || other.starts_with(path))
            }) {
                return Err("agent Onion state must be separate from human Onion state".into());
            }
        }
        private_dir(&dir)?;
        let lock = Arc::new(private_directory(&dir)?);
        lock.try_lock()
            .map_err(|_| "workspace agent Onion publication is already in use")?;
        Ok((dir, lock))
    }

    fn service(
        &self,
        dir: &Path,
        authority: &Authority,
    ) -> Result<(OnionServiceSpec, Option<client::Prepared>), String> {
        if matches!(self, Self::Legacy) {
            let pin = client::prepare(
                dir.parent().ok_or("missing agent custody root")?,
                dir,
                authority,
                client::Service::Agent,
                client::Operation::Startup,
            )?;
            let spec = OnionServiceSpec {
                id: OnionServiceId::new(workspace::NICKNAME).map_err(|error| error.to_string())?,
                plane: OnionPlane::Internal,
                locator_generation: pin.generation,
                config: pin.config.clone(),
            };
            return Ok((spec, Some(pin)));
        }
        let mut config = OnionServerConfig::new(dir.join("state"), dir.join("cache"));
        for path in [&config.state_dir, &config.cache_dir] {
            private_dir(path)?;
            private_directory(path)?;
        }
        config.nickname = workspace::NICKNAME.into();
        if matches!(self, Self::Workspace { chat: Some(_) }) {
            config.limits.max_circuits = DUAL_LIMITS.circuits - MANAGED_CLIENT_LIMIT;
            config.limits.max_streams = DUAL_LIMITS.streams - MANAGED_CLIENT_LIMIT;
        }
        workspace::restore_if_missing(dir)?;
        let expected = workspace::expected_locator(dir)?;
        // The manager needs a pin even for the first launch. A recorded
        // identity may only be restored or verified, never replaced.
        let stored = OnionServer::stored_identity(&config).map_err(|error| error.to_string())?;
        config.expected_locator = Some(match (expected, stored) {
            (Some(pin), Some(actual)) if pin == actual => pin,
            (Some(_), _) => return Err("workspace agent Onion identity changed".into()),
            (None, Some(actual)) => actual,
            (None, None) => {
                OnionServer::provision_identity(&config).map_err(|error| error.to_string())?
            }
        });
        Ok((
            OnionServiceSpec {
                id: OnionServiceId::new(workspace::NICKNAME).map_err(|error| error.to_string())?,
                plane: OnionPlane::Internal,
                locator_generation: LocatorGeneration::FIRST,
                config,
            },
            None,
        ))
    }

    fn record(
        &self,
        dir: &Path,
        locator: &OnionLocator,
        fixed: Option<&client::Prepared>,
    ) -> Result<(), String> {
        match (self, fixed) {
            (Self::Legacy, Some(pin)) => pin.require_locator(locator),
            (Self::Workspace { .. }, None) => {
                write_locator(&dir.join("locator"), locator)?;
                workspace::backup_now(dir)?;
                Ok(())
            }
            _ => Err("agent Onion identity adapter mismatch".into()),
        }
    }
}

pub(crate) fn legacy_identity(
    remote: &Path,
    config: &harw_config::ResolvedConfig,
    action: client::Operation,
) -> Result<(), String> {
    let policy: AgentToolPolicy =
        toml::from_str(&read_private_policy(remote)?).map_err(|_| "invalid R18 owner policy")?;
    if policy.service_nickname.is_some() {
        return Err("select the original legacy R18 identity policy first".into());
    }
    let authority = Authority::resolve(config, NODE_IDENTITY_NAMESPACE, &policy.listener_node)?;
    let pin =
        decode_hex(&policy.listener_fingerprint_hex).ok_or("invalid agent listener key pin")?;
    if !authority.matches(&pin) {
        return Err("agent listener authority changed".into());
    }
    let (path, _lock) = Publication::Legacy.lock_directory(remote)?;
    let owner = path.parent().ok_or("missing agent custody root")?;
    let _verified = client::prepare(owner, &path, &authority, client::Service::Agent, action)?;
    Ok(())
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
    startup: crate::session_listener::InitialOnionDispatch,
    policy: Arc<PublishedPolicy>,
    publication: Publication,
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
        startup: crate::session_listener::InitialOnionDispatch,
    ) -> Result<Self, String> {
        let text = read_private_policy(remote)?;
        let policy: AgentToolPolicy =
            toml::from_str(&text).map_err(|_| format!("invalid {POLICY}"))?;
        let publication = Publication::select(policy.service_nickname.as_deref(), human_onion)?;
        if policy.agent_id.is_empty()
            || policy.agent_id.len() > 128
            || !policy
                .agent_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            || policy.listener_node == policy.agent_node
            || policy.tools.is_empty()
            || policy.tools.len() > 2
            || !policy
                .tools
                .iter()
                .all(|tool| matches!(tool.as_str(), "fs.read" | "fs.list"))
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
        let agent_public_key =
            decode_hex(&policy.agent_public_key_hex).ok_or("invalid workspace agent public key")?;
        let agent_fingerprint =
            node_key_fingerprint(&agent_public_key).ok_or("invalid workspace agent public key")?;
        let key = KeyRef::latest(NODE_IDENTITY_NAMESPACE, policy.listener_node.as_str())
            .map_err(|_| "invalid agent listener AuthHub key reference")?;
        let public_key = client
            .public_key(&key)
            .await
            .map_err(|_| "agent listener public key is unavailable")?
            .into_vec();
        let local_fingerprint =
            node_key_fingerprint(&public_key).ok_or("invalid agent listener public key")?;
        if local_fingerprint != expected_local || local_fingerprint == agent_fingerprint {
            return Err("agent listener and agent pins must match their independent keys".into());
        }
        let signer = AuthHubNodeSigner::new(Arc::new(HubSign(client)), &policy.listener_node)
            .and_then(|signer| signer.with_self_check(public_key.clone()))
            .map_err(|_| "could not bind the agent listener AuthHub signer")?;
        let local = LocalNode::new(
            NodeIdentity {
                key_ref: format!(
                    "{NODE_IDENTITY_NAMESPACE}/{}",
                    policy.listener_node.as_str()
                ),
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
            startup,
            policy: Arc::new(PublishedPolicy::new(remote, &text)),
            publication,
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

    pub(super) fn tool_host(
        &self,
        host_dir: &Path,
        gateway_workspace: &Path,
    ) -> Result<ToolHost, String> {
        let record = RecordStore::new(host_dir)
            .load(&self.scope.session)
            .map_err(|_| "could not verify the configured hosted agent session")?
            .ok_or("the explicitly configured hosted agent session does not exist")?;
        if record.state.is_terminal()
            || record.tenant.as_ref() != Some(&self.scope.tenant)
            || record.workspace.as_deref() != Some(self.scope.workspace.as_str())
        {
            return Err(
                "hosted agent session does not match the configured tenant and workspace".into(),
            );
        }
        let registry = WorkspaceRegistry::build(
            gateway_workspace,
            [WorkspaceRegistration {
                tenant: self.scope.tenant.clone(),
                workspace: self.scope.workspace.clone(),
                root: self.workspace_root.clone(),
            }],
        )
        .map_err(
            |_| "configured agent workspace is outside the gateway workspace or unavailable",
        )?;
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
            || node_key_fingerprint(&human.identity.public_key)
                .is_none_or(|key| agent_keys.contains(&key))
            || human_pins.fingerprints().iter().any(|(node, key)| {
                agent_nodes
                    .iter()
                    .any(|agent| agent.as_str() == node.as_str())
                    || agent_keys.contains(key)
            })
            || devices
                .known()
                .any(|record| agent_nodes.contains(&&record.node_id))
        {
            return Err(
                "agent tool pins overlap the human listener, or owner policy is unavailable".into(),
            );
        }
        // Before the worker that adds devices starts.
        for (node, key) in agent_nodes.into_iter().zip(agent_keys) {
            human_pins.reserve(node, Some(key));
        }
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret).map_err(|_| "cannot issue a workspace agent credential")?;
        let credential = AgentCredential::new(blake3::hash(&secret).to_hex().to_string())
            .map_err(|_| "cannot issue a workspace agent credential")?;
        host.agents()
            .enroll_uia(
                credential.clone(),
                &self.scope.agent_id,
                Some(self.scope.tenant.clone()),
                &self.scope.grant_ceiling,
            )
            .map_err(|error| error.to_string())?;
        host.bind_tool_agent(&self.scope.session, &self.scope.agent_id)
            .map_err(|error| error.to_string())?;
        let intake = Arc::new(
            AgentToolIntake::with_authhub_peer(
                self.local.clone(),
                self.agent.clone(),
                credential,
                host,
                WsLimits::default(),
            )
            .map_err(|error| error.to_string())?,
        );

        let (dir, lock) = self.publication.lock_directory(&self.policy.remote)?;
        let authority = Authority::client(&self.local.identity)?;
        let (spec, fixed) = self.publication.service(&dir, &authority)?;
        let id = spec.id.clone();
        let manager = OnionServiceManager::new(DUAL_LIMITS, [spec])
            .map_err(|error| format!("agent Onion inventory: {error}"))?;
        let ready = Arc::new(AtomicBool::new(false));
        let handler = {
            let lock = Arc::clone(&lock);
            let intake = Arc::clone(&intake);
            let ready = Arc::clone(&ready);
            let startup = self.startup.clone();
            move |stream: AcceptedOnionStream| {
                // The manager retains this closure across supervisor restarts.
                let lock = Arc::clone(&lock);
                let intake = Arc::clone(&intake);
                let ready = ready.load(Ordering::Acquire) && startup.is_open();
                async move {
                    let _lock = lock;
                    let (io, ingress) = stream.into_parts();
                    let publication = ingress.publication();
                    if !ready
                        || !publication.is_live()
                        || publication.plane() != OnionPlane::Internal
                        || publication.service_id().as_str() != workspace::NICKNAME
                    {
                        return;
                    }
                    if let Err(error) = intake.serve(io, HANDSHAKE_TIMEOUT).await {
                        tracing::debug!(%error, "workspace agent Onion connection ended");
                    }
                }
            }
        };
        let supervisor = manager
            .start(&id, |_| {}, handler)
            .map_err(|error| format!("agent Onion publication: {error}"))?;
        let published: Result<(), String> = async {
            let publication = supervisor
                .wait_published(ONION_STARTUP_TIMEOUT)
                .await
                .ok_or("workspace agent Onion service could not publish")?;
            self.publication
                .record(&dir, publication.locator(), fixed.as_ref())?;
            if !self.policy.current() {
                return Err("workspace agent policy changed during publication".into());
            }
            publication
                .with_live(|| ready.store(true, Ordering::Release))
                .ok_or("workspace agent Onion publisher retired during startup")?;
            Ok(())
        }
        .await;
        if let Err(error) = published {
            intake.retire();
            supervisor.stop_and_join().await;
            return Err(error);
        }
        let policy = Arc::clone(&self.policy);
        let active = Arc::clone(&intake);
        let status = supervisor.status();
        let (stop, mut shutdown) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _identity_lock = fixed;
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    biased;
                    _ = &mut shutdown => break,
                    _ = tick.tick() => {}
                }
                if !policy.current() {
                    tracing::warn!(
                        "workspace agent publication retired after owner policy changed"
                    );
                    break;
                }
            }
            active.retire();
            supervisor.stop_and_join().await;
        });
        Ok(AgentToolsPublication {
            intake,
            task,
            stop: Some(stop),
            status,
            policy: Arc::clone(&self.policy),
        })
    }
}

pub(super) struct AgentToolsPublication {
    status: crate::session_listener::OnionPublicationStatus,
    policy: Arc<PublishedPolicy>,
    intake: Arc<AgentToolIntake>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl AgentToolsPublication {
    fn retire(&mut self) {
        self.intake.retire();
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }

    pub(super) async fn stop_and_join(mut self) {
        self.retire();
        if (&mut self.task).await.is_err() {
            tracing::warn!("workspace publisher shutdown could not be confirmed");
        }
    }

    pub(super) fn initial_status(&self) -> Option<crate::session_listener::OnionPublicationStatus> {
        (!self.task.is_finished() && self.policy.current()).then(|| self.status.clone())
    }
}

impl Drop for AgentToolsPublication {
    fn drop(&mut self) {
        // The policy task owns the supervisor and continues its teardown if
        // this guard is dropped or an explicit join is cancelled.
        self.retire();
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
    let unavailable =
        || format!("read a bounded owner-private {POLICY} before enabling workspace agent tools");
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
    (&file)
        .take(MAX_POLICY_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|_| unavailable())?;
    let after = file.metadata().map_err(|_| unavailable())?;
    if text.len() as u64 != before.len()
        || before.len() != after.len()
        || after.nlink() != 1
        || before.ctime() != after.ctime()
        || before.ctime_nsec() != after.ctime_nsec()
        || !harw_fsutil::same_file_at(dir.as_fd(), name, &file).map_err(|_| unavailable())?
    {
        return Err(unavailable());
    }
    Ok(text)
}

#[cfg(all(test, target_os = "linux"))]
mod live;

#[cfg(all(test, target_os = "linux"))]
mod withdrawal;

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn parallel_chat_requires_a_separate_workspace_before_provisioning() -> TestResult {
        let root = tempfile::tempdir()?;
        let remote = root.path().canonicalize()?;
        let chat = remote.join("chat");
        assert!(Publication::select(None, Some(chat.clone())).is_err());
        for invalid in ["", "harw-session", "harw-agent-internal", "harw-workspace "] {
            assert!(Publication::select(Some(invalid), None).is_err());
            assert!(Publication::select(Some(invalid), Some(chat.clone())).is_err());
        }
        let dir = remote.join(WORKSPACE_PUBLICATION);
        let alias = remote.join("alias");
        std::os::unix::fs::symlink(&remote, &alias)?;
        for overlap in [
            dir.clone(),
            dir.join("chat"),
            onion_identity::backup_dir(&dir),
            alias.join(WORKSPACE_PUBLICATION).join("new-chat"),
        ] {
            let selected = Publication::select(Some("harw-workspace"), Some(overlap))?;
            assert!(selected.lock_directory(&remote).is_err());
        }
        assert!(!dir.exists());
        assert!(!remote.join(LEGACY_PUBLICATION).exists());
        Ok(())
    }

    #[test]
    fn standalone_workspace_restores_only_its_selected_identity() -> TestResult {
        for (setting, folder, nickname, other) in [
            (
                None,
                LEGACY_PUBLICATION,
                "harw-session",
                WORKSPACE_PUBLICATION,
            ),
            (
                Some("harw-workspace"),
                WORKSPACE_PUBLICATION,
                "harw-workspace",
                LEGACY_PUBLICATION,
            ),
        ] {
            let root = tempfile::tempdir()?;
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
            let selected = Publication::select(setting, None)?;
            let (dir, lock) = selected.lock_directory(root.path())?;
            assert!(dir.ends_with(folder));
            assert!(selected.lock_directory(root.path()).is_err());
            let (service, fixed) = selected.service(&dir, &Authority::fixture(91))?;
            assert_eq!(service.config.nickname, nickname);
            assert_eq!(service.config.limits.max_circuits, 64);
            assert_eq!(service.config.limits.max_streams, 64);
            let locator = service
                .config
                .expected_locator
                .as_ref()
                .ok_or("missing pin")?;
            selected.record(&dir, locator, fixed.as_ref())?;
            drop(fixed);
            drop(lock);

            fs::remove_dir_all(&service.config.state_dir)?;
            let (dir, _lock) = selected.lock_directory(root.path())?;
            let (restored, fixed) = selected.service(&dir, &Authority::fixture(91))?;
            assert_eq!(restored.config.expected_locator.as_ref(), Some(locator));
            assert_eq!(
                OnionServer::stored_identity(&restored.config)?.as_ref(),
                Some(locator)
            );
            let mismatched = OnionLocator::new(locator.host(), 9443)?;
            write_locator(&dir.join("locator"), &mismatched)?;
            drop(fixed);
            assert!(selected.service(&dir, &Authority::fixture(91)).is_err());
            assert_eq!(
                OnionServer::stored_identity(&restored.config)?.as_ref(),
                Some(locator)
            );
            assert!(!root.path().join(other).exists());
            assert!(!onion_identity::backup_dir(&root.path().join(other)).exists());
        }
        Ok(())
    }

    #[test]
    fn workspace_and_chat_reserve_the_process_budget_before_launch() -> TestResult {
        fn reserve(
            spec: OnionServiceSpec,
        ) -> Result<harw_onion::OnionSupervisor, harw_onion::OnionError> {
            let id = spec.id.clone();
            OnionServiceManager::new(DUAL_LIMITS, [spec])?.start(&id, |_| {}, |_| async {})
        }

        let root = tempfile::tempdir()?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        let chat = root.path().join("chat");
        let selected = Publication::select(Some("harw-workspace"), Some(chat.clone()))?;
        let (dir, _lock) = selected.lock_directory(root.path())?;
        let (service, _fixed) = selected.service(&dir, &Authority::fixture(91))?;
        assert_eq!(service.id.as_str(), "harw-workspace");
        assert_eq!(service.config.nickname, "harw-workspace");
        assert_eq!(service.plane, OnionPlane::Internal);
        assert_eq!(service.locator_generation, LocatorGeneration::FIRST);
        assert_eq!(service.config.limits.max_circuits, 24);
        assert_eq!(service.config.limits.max_streams, 24);
        let mut config = OnionServerConfig::new(chat.join("state"), chat.join("cache"));
        private_dir(&config.state_dir)?;
        private_dir(&config.cache_dir)?;
        config.expected_locator = Some(OnionServer::provision_identity(&config)?);
        config.limits.max_circuits = MANAGED_CLIENT_LIMIT;
        config.limits.max_streams = MANAGED_CLIENT_LIMIT;
        let client = OnionServiceSpec {
            id: OnionServiceId::new(harw_protocol::channel::CLIENT_ONION_SERVICE)?,
            plane: OnionPlane::Client,
            locator_generation: LocatorGeneration::FIRST,
            config,
        };
        // Enter the runtime only. Reservations happen synchronously and
        // neither publisher can poll a network future on this thread.
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let _entered = runtime.enter();
        let _workspace = reserve(service.clone())?;
        assert!(reserve(service).is_err());
        let mut extra = client.clone();
        extra.config.limits.max_circuits += 1;
        assert!(reserve(extra).is_err());
        let mut extra = client.clone();
        extra.config.limits.max_streams += 1;
        assert!(reserve(extra).is_err());
        let _chat = reserve(client)?;
        Ok(())
    }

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
