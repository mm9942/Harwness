//! Direct human R18 workspace reader. An owner supplies the exact gateway
//! pin and agent grant separately from every Chat, Hub and UIA identity.
//! The client shares only the embedded Tor runtime, never an authenticated
//! connection, signer, session, draft or transcript.

use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

use harw_node_transport::{LocalNode, node_key_fingerprint};
use harwness_sdk::{
    RemoteCallErrorKind, RemoteConnectErrorKind, SdkError, SessionId, WorkspaceAgentConnection,
    WorkspaceAgentError, WorkspaceAgentTarget, WorkspaceAgentTool,
};
use serde::Deserialize;
use tokio::{runtime::Handle, sync::OwnedSemaphorePermit};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use zeroize::Zeroizing;

use super::{
    ConnectionPhase, ConnectionRoute, Link, MobileCore, ServerProfile, Shared,
    route::OptionalOnionRoute,
};
use crate::{DeviceEnrollment, identity::restore_identity};

#[cfg(feature = "local-host")]
mod agent;
#[cfg(feature = "local-host")]
pub(crate) use agent::local_agent_folder;

const MAX_TARGET: usize = 12 * 1024;
const MAX_DISPLAY: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error, uniffi::Error)]
pub enum MobileWorkspaceError {
    #[error("The selected Onion connection changed")]
    SourceChanged,
    #[error("The selected workspace pin is invalid")]
    InvalidTarget,
    #[error("The workspace agent identity does not match the grant")]
    WrongAgent,
    #[error("The selected gateway denied or withdrew the grant")]
    Denied,
    #[error("The selected workspace could not be reached")]
    Unavailable,
    #[error("Expected a workspace-relative path")]
    InvalidPath,
    #[error("The workspace could not read this path")]
    Failed,
}
use MobileWorkspaceError as Error;
type Result<T> = std::result::Result<T, Error>;

fn remote_failure(kind: RemoteCallErrorKind) -> Error {
    match kind {
        RemoteCallErrorKind::AuthorityDenied
        | RemoteCallErrorKind::AuthorityRevoked
        | RemoteCallErrorKind::ToolRefused => Error::Denied,
        _ => Error::Unavailable,
    }
}

fn connect_failure(error: SdkError) -> Error {
    use RemoteConnectErrorKind as Kind;
    match error {
        SdkError::RemoteConnect(error) => match error.kind() {
            Kind::PinMismatch | Kind::UnknownPeer => Error::InvalidTarget,
            Kind::AuthorityDenied | Kind::AuthorityRevoked => Error::Denied,
            Kind::Cancelled => Error::SourceChanged,
            _ => Error::Unavailable,
        },
        SdkError::RemoteCall(kind) => remote_failure(kind),
        _ => Error::Unavailable,
    }
}

#[derive(Clone, uniffi::Record)]
pub struct MobileWorkspacePin {
    pub agent_node: String,
    pub agent_public_key_hex: String,
    pub agent_fingerprint_hex: String,
}

#[derive(Clone, uniffi::Record)]
pub struct MobileWorkspaceSource {
    pub gateway_node: String,
    pub gateway_fingerprint_hex: String,
    pub session: String,
}

#[derive(Clone, uniffi::Record)]
pub struct MobileWorkspaceTools {
    pub read: bool,
    pub list_directory: bool,
}

/// The folder the owner offers to the on-device assistant as read tools.
#[derive(Clone, uniffi::Record)]
pub struct MobileAgentWorkspace {
    pub source: MobileWorkspaceSource,
    /// What the grant allowed at the selection; nothing once it has ended.
    pub tools: MobileWorkspaceTools,
    /// Whether the assistant can still use it.
    pub current: bool,
}

#[derive(uniffi::Record)]
pub struct MobileWorkspaceRead {
    pub text: String,
    pub truncated: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    onion: String,
    gateway_node: String,
    gateway_public_key_hex: String,
    agent_node: String,
    agent_fingerprint_hex: String,
    session: String,
}

fn display_safe(c: char) -> bool {
    !c.is_control()
        && !matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn admit(
    bytes: &[u8],
    pin: &MobileWorkspacePin,
    human: &DeviceEnrollment,
    profile: &ServerProfile,
) -> Result<(WorkspaceAgentTarget, MobileWorkspaceSource)> {
    if bytes.len() > MAX_TARGET {
        return Err(Error::InvalidTarget);
    }
    let raw = std::str::from_utf8(bytes).map_err(|_| Error::InvalidTarget)?;
    let grant: Grant = toml::from_str(raw).map_err(|_| Error::InvalidTarget)?;
    if grant.agent_node != pin.agent_node
        || !grant
            .agent_fingerprint_hex
            .eq_ignore_ascii_case(&pin.agent_fingerprint_hex)
    {
        return Err(Error::WrongAgent);
    }
    for value in [&grant.gateway_node, &grant.session] {
        if value.len() > 256
            || value.trim() != value
            || value.is_empty()
            || !value.chars().all(display_safe)
        {
            return Err(Error::InvalidTarget);
        }
    }
    let collision = |node: &str, key: &str| {
        grant.gateway_node == node
            || grant.gateway_public_key_hex.eq_ignore_ascii_case(key)
            || pin.agent_node == node
            || pin.agent_public_key_hex.eq_ignore_ascii_case(key)
    };
    if collision(&human.node_id, &human.public_key_hex)
        || collision(&profile.server_node_id, &profile.server_public_key_hex)
        || grant.gateway_node == pin.agent_node
        || grant
            .gateway_public_key_hex
            .eq_ignore_ascii_case(&pin.agent_public_key_hex)
        || profile
            .owner_status_hub
            .as_ref()
            .is_some_and(|hub| collision(&hub.node_id, &hub.public_key_hex))
    {
        return Err(Error::InvalidTarget);
    }
    let public = hex::decode(&grant.gateway_public_key_hex).map_err(|_| Error::InvalidTarget)?;
    let fingerprint = node_key_fingerprint(&public).ok_or(Error::InvalidTarget)?;
    let session = SessionId::new(&grant.session).map_err(|_| Error::InvalidTarget)?;
    let target = WorkspaceAgentTarget::new(&grant.onion, &grant.gateway_node, public, session)
        .map_err(|_| Error::InvalidTarget)?;
    for reserved in [
        profile.onion.as_ref(),
        profile.owner_status_hub.as_ref().map(|hub| &hub.onion),
    ]
    .into_iter()
    .flatten()
    {
        let locator: harw_onion::OnionLocator =
            reserved.parse().map_err(|_| Error::InvalidTarget)?;
        if target.locator() == &locator {
            return Err(Error::InvalidTarget);
        }
    }
    Ok((
        target,
        MobileWorkspaceSource {
            gateway_node: grant.gateway_node,
            gateway_fingerprint_hex: hex::encode(fingerprint),
            session: grant.session,
        },
    ))
}

struct Owner {
    runtime: Handle,
    shared: Arc<Shared>,
    link: Arc<Link>,
    profile: ServerProfile,
    route: OptionalOnionRoute,
    local: LocalNode,
    human: DeviceEnrollment,
    stop: CancellationToken,
}

impl Owner {
    fn check(&self) -> Result<()> {
        let state = self.shared.state();
        if self.stop.is_cancelled()
            || self.route.lifetime.is_retired()
            || state.phase != ConnectionPhase::Connected
            || !state.same_link(&self.link)
            || state.route != Some(ConnectionRoute::Onion)
            || !state
                .profile
                .as_ref()
                .is_some_and(|p| p.profile == self.profile)
        {
            return Err(Error::SourceChanged);
        }
        Ok(())
    }

    async fn run<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        self.check()?;
        let owner = Arc::clone(self);
        let task = self.runtime.spawn(async move {
            tokio::select! {
                biased;
                () = owner.stop.cancelled() => Err(Error::SourceChanged),
                () = owner.route.lifetime.retired() => Err(Error::SourceChanged),
                () = tokio::time::sleep(Duration::from_secs(60)) => Err(Error::Unavailable),
                result = work => result,
            }
        });
        let result = AbortOnDropHandle::new(task)
            .await
            .map_err(|_| Error::SourceChanged)?;
        self.check()?;
        result
    }

    /// One visit at a time. A busy workspace is an error, never a wait.
    fn visit_permit(&self) -> Result<OwnedSemaphorePermit> {
        Arc::clone(
            self.shared
                .workspace_visits
                .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(1))),
        )
        .try_acquire_owned()
        .map_err(|_| Error::Unavailable)
    }

    /// Dials the exact target once and learns what the grant allows.
    async fn dial(
        &self,
        target: &WorkspaceAgentTarget,
    ) -> Result<(WorkspaceAgentConnection, MobileWorkspaceTools)> {
        let scope = harw_session_remote::agent_tool_isolation().map_err(|_| Error::Unavailable)?;
        let stream = self
            .shared
            .dialer
            .dial_isolated(&self.route, target.locator(), scope, &self.stop)
            .await
            .map_err(|_| Error::Unavailable)?;
        self.check()?;
        let connection =
            WorkspaceAgentConnection::connect_over(target, &self.local, stream, &self.stop)
                .await
                .map_err(connect_failure)?;
        let tools = MobileWorkspaceTools {
            read: connection.tools().contains(&WorkspaceAgentTool::Read),
            list_directory: connection
                .tools()
                .contains(&WorkspaceAgentTool::ListDirectory),
        };
        Ok((connection, tools))
    }
}

/// The SDK consumes the authenticated connection on every attempt.
async fn read_once(
    connection: WorkspaceAgentConnection,
    path: &str,
    directory: bool,
    limit: usize,
) -> Result<MobileWorkspaceRead> {
    let response = if directory {
        connection.list_dir(path).await
    } else {
        connection.read(path).await
    }
    .map_err(|error| match error {
        WorkspaceAgentError::NotGranted => Error::Denied,
        WorkspaceAgentError::InvalidPath => Error::InvalidPath,
        WorkspaceAgentError::OperationFailed => Error::Failed,
        WorkspaceAgentError::Remote(kind) => remote_failure(kind),
        _ => Error::Unavailable,
    })?;
    display_result(response.value(), limit)
}

#[derive(uniffi::Object)]
pub struct MobileWorkspaceAgent {
    owner: Arc<Owner>,
    pin: MobileWorkspacePin,
}

#[derive(uniffi::Object)]
pub struct MobileWorkspaceTarget {
    owner: Arc<Owner>,
    target: WorkspaceAgentTarget,
    source: MobileWorkspaceSource,
}

#[derive(uniffi::Object)]
pub struct MobileWorkspaceVisit {
    owner: Arc<Owner>,
    connection: Mutex<Option<(WorkspaceAgentConnection, OwnedSemaphorePermit)>>,
    tools: MobileWorkspaceTools,
}

#[uniffi::export]
impl MobileCore {
    /// This seed is generated and sealed separately from the phone's enrollment.
    pub fn workspace_agent(
        &self,
        expected_profile: ServerProfile,
        seed: Vec<u8>,
    ) -> Result<Arc<MobileWorkspaceAgent>> {
        let seed = Zeroizing::new(seed);
        let (link, profile) = {
            let state = self.shared.state();
            let link = state.active().map_err(|_| Error::SourceChanged)?;
            let profile = state
                .profile
                .as_ref()
                .filter(|p| p.profile == expected_profile && p.onion.is_some())
                .ok_or(Error::SourceChanged)?;
            if state.route != Some(ConnectionRoute::Onion) {
                return Err(Error::SourceChanged);
            }
            (link, profile.clone())
        };
        let route = self
            .shared
            .dialer
            .auxiliary_onion_route(&profile)
            .map_err(|_| Error::SourceChanged)?;
        let (agent, local) =
            restore_identity(&seed, "Harw Workspace".into()).map_err(|_| Error::WrongAgent)?;
        if agent.node_id == self.enrollment.node_id
            || local.identity.public_key == self.local.identity.public_key
        {
            return Err(Error::WrongAgent);
        }
        let fingerprint =
            node_key_fingerprint(&local.identity.public_key).ok_or(Error::WrongAgent)?;
        let owner = Owner {
            runtime: self
                .runtime
                .as_ref()
                .ok_or(Error::SourceChanged)?
                .handle()
                .clone(),
            shared: Arc::clone(&self.shared),
            stop: link.stop.child_token(),
            link,
            profile: expected_profile,
            route,
            local,
            human: self.enrollment.clone(),
        };
        owner.check()?;
        Ok(Arc::new(MobileWorkspaceAgent {
            owner: Arc::new(owner),
            pin: MobileWorkspacePin {
                agent_node: agent.node_id,
                agent_public_key_hex: agent.public_key_hex,
                agent_fingerprint_hex: hex::encode(fingerprint),
            },
        }))
    }
}

#[uniffi::export]
impl MobileWorkspaceAgent {
    pub fn pin(&self) -> Result<MobileWorkspacePin> {
        self.owner.check()?;
        Ok(self.pin.clone())
    }

    pub fn review(&self, document: Vec<u8>) -> Result<Arc<MobileWorkspaceTarget>> {
        self.owner.check()?;
        let (target, source) = admit(&document, &self.pin, &self.owner.human, &self.owner.profile)?;
        Ok(Arc::new(MobileWorkspaceTarget {
            owner: Arc::clone(&self.owner),
            target,
            source,
        }))
    }

    pub fn retire(&self) {
        self.owner.stop.cancel();
    }

    pub fn is_current(&self) -> bool {
        self.owner.check().is_ok()
    }
}

#[uniffi::export]
impl MobileWorkspaceTarget {
    pub fn source(&self) -> MobileWorkspaceSource {
        self.source.clone()
    }

    pub async fn connect(&self) -> Result<Arc<MobileWorkspaceVisit>> {
        let owner = Arc::clone(&self.owner);
        let target = self.target.clone();
        let permit = owner.visit_permit()?;
        self.owner
            .run(async move {
                let (connection, tools) = owner.dial(&target).await?;
                Ok(Arc::new(MobileWorkspaceVisit {
                    owner,
                    connection: Mutex::new(Some((connection, permit))),
                    tools,
                }))
            })
            .await
    }

    /// Offers this exact folder to the assistant of the on-device chats, from
    /// their next message on. Only the owner calls this, never a model. The
    /// choice outlives this view and ends with the Onion connection.
    pub async fn use_for_local_agent(&self) -> Result<MobileAgentWorkspace> {
        #[cfg(feature = "local-host")]
        {
            agent::select(&self.owner, &self.target, &self.source).await
        }
        #[cfg(not(feature = "local-host"))]
        {
            Err(Error::Unavailable)
        }
    }
}

/// The folder offered to the on-device assistant, also after it has ended.
#[uniffi::export]
pub fn local_agent_workspace() -> Option<MobileAgentWorkspace> {
    #[cfg(feature = "local-host")]
    {
        agent::selected()
    }
    #[cfg(not(feature = "local-host"))]
    {
        None
    }
}

/// Takes the folder away from the on-device assistant, or ends the attempt to
/// offer one.
#[uniffi::export]
pub fn stop_local_agent_workspace() {
    #[cfg(feature = "local-host")]
    local_agent_folder().clear();
}

#[uniffi::export]
impl MobileWorkspaceVisit {
    pub fn tools(&self) -> Result<MobileWorkspaceTools> {
        self.owner.check()?;
        Ok(self.tools.clone())
    }

    pub async fn read(&self, path: String, directory: bool) -> Result<MobileWorkspaceRead> {
        let (connection, permit) = self
            .connection
            .lock()
            .map_err(|_| Error::SourceChanged)?
            .take()
            .ok_or(Error::SourceChanged)?;
        if path.len() > 4096 || !path.chars().all(display_safe) {
            return Err(Error::InvalidPath);
        }
        self.owner
            .run(async move {
                let _permit = permit;
                read_once(connection, &path, directory, MAX_DISPLAY).await
            })
            .await
    }
}

fn display_result(value: &serde_json::Value, limit: usize) -> Result<MobileWorkspaceRead> {
    let source = serde_json::to_string_pretty(value).map_err(|_| Error::Failed)?;
    let mut text = String::new();
    for c in source.chars() {
        let c = if display_safe(c) || c == '\n' {
            c
        } else {
            '\u{fffd}'
        };
        if text.len() + c.len_utf8() > limit {
            return Ok(MobileWorkspaceRead {
                text,
                truncated: true,
            });
        }
        text.push(c);
    }
    Ok(MobileWorkspaceRead {
        text,
        truncated: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONION: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443";

    #[test]
    fn exact_grant_excludes_phone_hub_and_another_agent() -> Result<()> {
        let human = DeviceEnrollment {
            version: 1,
            node_id: "human".into(),
            public_key_hex: "21".repeat(1952),
            label: "Phone".into(),
        };
        let pin = MobileWorkspacePin {
            agent_node: "reader".into(),
            agent_public_key_hex: "22".repeat(1952),
            agent_fingerprint_hex: "ab".repeat(32),
        };
        let mut profile = ServerProfile {
            version: 1,
            label: "Chat".into(),
            endpoint: String::new(),
            server_node_id: "chat".into(),
            server_public_key_hex: "23".repeat(1952),
            onion: Some(ONION.replace(":443", ":8000")),
            admin_url: None,
            owner_status_hub: None,
        };
        let source = format!(
            "onion = '{ONION}'\ngateway_node = 'reader-service'\ngateway_public_key_hex = '{}'\nagent_node = 'reader'\nagent_fingerprint_hex = '{}'\nsession = 'owner-review'\n",
            "24".repeat(1952),
            pin.agent_fingerprint_hex
        );
        let read = |s: &str, p: &ServerProfile| admit(s.as_bytes(), &pin, &human, p);
        let (target, review) = read(&source, &profile)?;
        assert_eq!(target.session_id().as_str(), "owner-review");
        assert_eq!(target.node_id(), review.gateway_node);
        assert!(matches!(
            read(&source.replace("'reader'", "'someone-else'"), &profile),
            Err(Error::WrongAgent)
        ));
        assert!(matches!(
            read(
                &source.replace(&"ab".repeat(32), &"cd".repeat(32)),
                &profile
            ),
            Err(Error::WrongAgent)
        ));
        assert!(read(&source.replace("reader-service", "human"), &profile).is_err());
        assert!(
            read(
                &source.replace(&"24".repeat(1952), &"23".repeat(1952)),
                &profile
            )
            .is_err()
        );
        assert!(read(&format!("{source}extra = true"), &profile).is_err());
        assert!(
            read(
                &source.replace("owner-review", "owner\u{202e}review"),
                &profile
            )
            .is_err()
        );
        assert!(read(&" ".repeat(MAX_TARGET + 1), &profile).is_err());
        profile.owner_status_hub = Some(crate::OwnerStatusHubPin {
            node_id: "hub".into(),
            public_key_hex: "25".repeat(1952),
            onion: ONION.into(),
        });
        assert!(read(&source, &profile).is_err());
        Ok(())
    }

    #[test]
    fn display_drops_direction_overrides_and_never_splits_a_codepoint() -> Result<()> {
        let result = display_result(
            &serde_json::json!({"line":format!("x\u{202e}{}", "ä".repeat(MAX_DISPLAY))}),
            MAX_DISPLAY,
        )?;
        assert!(result.truncated && result.text.len() <= MAX_DISPLAY);
        assert!(!result.text.contains('\u{202e}'));
        assert!(result.text.contains('\u{fffd}'));
        Ok(())
    }

    #[test]
    fn each_reader_has_its_own_limit_and_says_when_it_cut() -> Result<()> {
        let value = serde_json::json!("ä".repeat(100));
        let cut = display_result(&value, 64)?;
        assert!(cut.truncated && cut.text.len() <= 64 && !cut.text.is_empty());
        let whole = display_result(&value, 1024)?;
        assert!(!whole.truncated && whole.text == format!("\"{}\"", "ä".repeat(100)));
        Ok(())
    }
}
