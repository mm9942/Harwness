//! Trusted local agent enrollment and a closed, scope-bound R18 port.

#[cfg(target_os = "linux")]
pub mod read_only;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use harw_protocol::agent_tools::{
    AgentToolPort, BoundToolCall, FEATURE, InternalToolPublication, RuntimeBinding, ScopedTools,
    ToolScope, digest,
};
use harw_protocol::session_port::{PortError, PortFuture, SessionPort, ToolPort};
use harw_protocol::session_wire::{
    ClientCaps, HelloAck, HelloParams, TOOL_GATEWAY_WIRE_MINOR, ToolCallResultFrame,
    ToolCancelParams, ToolListParams,
};
use harw_types::{
    ApprovalActor, AuthStrength, ContentDigest, IngressSurface, NodeId, PermissionTier, Principal,
    PrincipalKind, SessionId, TenantId, ToolCallId, TrustZone, WorkspaceId,
};

use crate::tool_host::StandaloneToolAuthority;
use crate::{
    AgentCredential, ClientIdentity, ConnectionId, HostConnection, HostError, SessionHost,
    ToolGrant,
};

/// One row from the local Owner's policy, after checking the exact node key
/// against all human pins and device records. Never deserialized from a client.
#[derive(Clone, Debug)]
pub struct AgentEnrollment {
    pub caller: NodeId,
    pub caller_key: ContentDigest,
    pub runtime: RuntimeBinding,
    pub runtime_proof: ContentDigest,
    pub tenant: TenantId,
    pub session: SessionId,
    pub workspace: WorkspaceId,
    pub tools: ToolGrant,
}

/// Trusted local authority for the exact standalone root-agent session lease.
/// The gateway's Owner policy supplies this check.
pub type RuntimeIsCurrent = dyn Fn(&RuntimeBinding, &SessionId) -> bool + Send + Sync;

struct IssuedAgent {
    enrollment: AgentEnrollment,
    credential: AgentCredential,
    id: String,
}

pub struct RemoteAgents {
    host: Arc<SessionHost>,
    node: NodeId,
    node_key: ContentDigest,
    policy: ContentDigest,
    current: Arc<dyn Fn() -> bool + Send + Sync>,
    runtime_current: Arc<RuntimeIsCurrent>,
    agents: HashMap<NodeId, IssuedAgent>,
}

impl RemoteAgents {
    /// Issue and bind the local Owner's selected principals at startup. The
    /// closure retires the mounted generation when the exact policy changes.
    pub fn issue(
        host: Arc<SessionHost>,
        node: NodeId,
        node_key: ContentDigest,
        policy: ContentDigest,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
        runtime_current: Arc<RuntimeIsCurrent>,
        enrollments: Vec<AgentEnrollment>,
    ) -> Result<Self, HostError> {
        if host.tool_host().node() != Some(node.as_str()) || !host.tool_host().sandbox_available() {
            return Err(HostError::Denied(
                "agent workspace tool host unavailable".into(),
            ));
        }
        let mut callers = HashSet::new();
        let mut keys = BTreeSet::new();
        let mut proofs = BTreeSet::new();
        for row in &enrollments {
            if row.caller == node
                || row.caller_key == node_key
                || !callers.insert(row.caller.clone())
                || !keys.insert(row.caller_key)
                || !proofs.insert(row.runtime_proof)
                || row.tools.to_names().is_empty()
                || !row.tools.to_names().iter().all(|tool| {
                    matches!(tool.as_str(), "fs.read" | "fs.list")
                        && host.tool_host().serves_on_route(tool, true)
                })
            {
                return Err(HostError::Denied(
                    "invalid or duplicate local agent enrollment".into(),
                ));
            }
            host.agents().uia_ceiling().narrow_to(&row.tools)?;
            host.require_agent_tool_workspace(&row.session, &row.tenant, &row.workspace)?;
        }
        if !current() {
            return Err(HostError::Revoked);
        }
        let mut agents = HashMap::new();
        for enrollment in enrollments {
            let id = format!("agent:{}", enrollment.caller.as_str());
            let credential = AgentCredential::new(enrollment.runtime_proof.to_string())?;
            host.agents().enroll_remote_uia(
                credential.clone(),
                id.clone(),
                enrollment.tenant.clone(),
                &enrollment.tools,
            )?;
            host.bind_tool_agent(&enrollment.session, &id)?;
            agents.insert(
                enrollment.caller.clone(),
                IssuedAgent {
                    enrollment,
                    credential,
                    id,
                },
            );
        }
        Ok(Self {
            host,
            node,
            node_key,
            policy,
            current,
            runtime_current,
            agents,
        })
    }

    pub fn destination(&self) -> &NodeId {
        &self.node
    }

    /// The mount and the accepted transport must prove this exact local service identity.
    #[must_use]
    pub fn matches_destination(&self, node: &NodeId, fingerprint: [u8; 32]) -> bool {
        node == &self.node && self.node_key.as_bytes() == &fingerprint
    }

    /// Only call at an authenticated ingress after comparing the channel's
    /// sealed key witness. The asserted ID and key are never request fields.
    pub fn admit(
        self: &Arc<Self>,
        caller: &NodeId,
        key: [u8; 32],
        runtime_proof: &[u8; 32],
    ) -> Result<BoundAgentTools, HostError> {
        let issued = self.agents.get(caller).ok_or(HostError::NotFound)?;
        if !self.current_for(caller)
            || issued.enrollment.caller_key.as_bytes() != &key
            || issued.enrollment.runtime_proof != ContentDigest::of(runtime_proof)
        {
            return Err(HostError::Denied("agent credential unavailable".into()));
        }
        let resolved = self
            .host
            .agents()
            .resolve(&issued.credential)
            .ok_or(HostError::Revoked)?;
        let grant_revision = self.host.agents().state(&issued.id)?.revision;
        let connection = ConnectionId::next();
        let identity = ClientIdentity {
            principal: Principal::trusted_ingress(
                PrincipalKind::Model,
                &issued.id,
                IngressSurface::Gateway,
                PermissionTier::Observer,
            ),
            tenant: resolved.tenant,
            caps: ClientCaps::TOOL_CALL,
            device: None,
            authenticated_node: Some(caller.clone()),
            authenticated_key_fingerprint: Some(key),
            actor: ApprovalActor::Operator {
                id: issued.id.clone(),
            },
            label: issued.id.clone(),
            zone: TrustZone::Remote,
            strength: AuthStrength::MutualTls,
            connection,
            agent: Some(resolved.principal),
        };
        let port = Arc::new(self.host.connect_tool_agent(identity)?);
        let authority = AgentAdmission {
            directory: self.clone(),
            caller: caller.clone(),
            port,
            grant_revision,
            retired: Arc::new(AtomicBool::new(false)),
            transport: None,
        };
        if !authority.current() {
            return Err(HostError::Revoked);
        }
        Ok(BoundAgentTools {
            authority,
            negotiated: AtomicBool::new(false),
            calls: Mutex::new(HashMap::new()),
        })
    }

    fn current_for(&self, caller: &NodeId) -> bool {
        (self.current)()
            && self.agents.get(caller).is_some_and(|issued| {
                !self.host.agents().is_revoked(&issued.id)
                    && (self.runtime_current)(
                        &issued.enrollment.runtime,
                        &issued.enrollment.session,
                    )
            })
    }
}

#[derive(Clone)]
struct AgentAdmission {
    directory: Arc<RemoteAgents>,
    caller: NodeId,
    port: Arc<HostConnection>,
    grant_revision: u64,
    retired: Arc<AtomicBool>,
    transport: Option<(InternalToolPublication, Arc<dyn Fn() -> bool + Send + Sync>)>,
}

impl AgentAdmission {
    fn current(&self) -> bool {
        if self.retired.load(Ordering::Acquire)
            || self.directory.host.is_draining()
            || !self.port.identity_is_current()
            || self
                .transport
                .as_ref()
                .is_some_and(|(_, current)| !current())
            || !self.directory.current_for(&self.caller)
        {
            return false;
        }
        let Some(issued) = self.directory.agents.get(&self.caller) else {
            return false;
        };
        let row = &issued.enrollment;
        self.directory
            .host
            .agents()
            .state(&issued.id)
            .is_ok_and(|state| {
                !state.revoked
                    && state.standalone_lease
                    && state.tenant.as_ref() == Some(&row.tenant)
                    && state.revision == self.grant_revision
            })
            && self
                .directory
                .host
                .require_agent_tool_workspace(&row.session, &row.tenant, &row.workspace)
                .is_ok()
    }
}

pub struct BoundAgentTools {
    authority: AgentAdmission,
    negotiated: AtomicBool,
    calls: Mutex<HashMap<ToolCallId, CallAdmission>>,
}

impl Drop for BoundAgentTools {
    fn drop(&mut self) {
        self.retire();
    }
}

const MAX_CALL_IDS: usize = 1024;

enum CallAdmission {
    CancelledBeforeCall,
    Seen(Arc<AtomicBool>),
}

impl BoundAgentTools {
    /// Attach the exact sealed transport's publication and per-request current
    /// witness at internal listener composition. No-Tor local calls omit it.
    pub fn bind_internal_transport(
        mut self,
        publication: InternalToolPublication,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        self.authority.transport = Some((publication, current));
        self
    }

    pub fn session_port(&self) -> Arc<dyn SessionPort> {
        self.authority.port.clone()
    }

    pub fn current(&self) -> bool {
        self.authority.current()
    }

    pub fn retire(&self) {
        if !self.authority.retired.swap(true, Ordering::AcqRel) {
            self.authority.directory.host.tool_host().cancel_connection(
                self.authority.port.identity().connection,
                "agent tool connection retired",
            );
        }
    }

    fn check(&self) -> Result<(), PortError> {
        if !self.current() {
            return Err(PortError::Revoked);
        }
        if !self.negotiated.load(Ordering::Acquire) {
            return Err(PortError::Denied("agent tools negotiation required".into()));
        }
        Ok(())
    }

    fn reserve_call(&self, id: &ToolCallId) -> Result<Arc<AtomicBool>, PortError> {
        let mut calls = self
            .calls
            .lock()
            .map_err(|_| PortError::Transport("agent call table unavailable".into()))?;
        if let Some(state) = calls.get(id) {
            return match state {
                CallAdmission::CancelledBeforeCall => Err(PortError::Denied(
                    "agent call cancelled before admission".into(),
                )),
                CallAdmission::Seen(_) => Err(PortError::Denied(
                    "agent call id already used on this connection".into(),
                )),
            };
        }
        if calls.len() >= MAX_CALL_IDS {
            return Err(PortError::Busy(
                "agent tool connection exhausted its request id budget".into(),
            ));
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        calls.insert(id.clone(), CallAdmission::Seen(cancelled.clone()));
        Ok(cancelled)
    }

    fn record_cancel(&self, id: &ToolCallId) -> Result<(), PortError> {
        let mut calls = self
            .calls
            .lock()
            .map_err(|_| PortError::Transport("agent call table unavailable".into()))?;
        match calls.get(id) {
            Some(CallAdmission::Seen(flag)) => flag.store(true, Ordering::Release),
            Some(CallAdmission::CancelledBeforeCall) => {}
            None if calls.len() < MAX_CALL_IDS => {
                calls.insert(id.clone(), CallAdmission::CancelledBeforeCall);
            }
            None => {} // The saturated connection cannot admit another call.
        }
        Ok(())
    }

    async fn scoped_tools(&self) -> Result<ScopedTools, PortError> {
        self.check()?;
        let issued = self
            .authority
            .directory
            .agents
            .get(&self.authority.caller)
            .ok_or(PortError::Revoked)?;
        let row = &issued.enrollment;
        let host = &self.authority.directory.host;
        let tools = self
            .authority
            .port
            .list_tools(ToolListParams {
                session_id: row.session.clone(),
            })
            .await?
            .tools;
        if !self.current() {
            return Err(PortError::Revoked);
        }
        let descriptors = digest(&tools).map_err(encoding_error)?;
        Ok(ScopedTools {
            scope: ToolScope {
                node: self.authority.directory.node.clone(),
                node_key: self.authority.directory.node_key,
                caller: row.caller.clone(),
                caller_key: row.caller_key,
                agent: issued.id.clone(),
                runtime: row.runtime.clone(),
                tenant: row.tenant.clone(),
                session: row.session.clone(),
                workspace: row.workspace.clone(),
                host_epoch: host.epoch(),
                connection: self.authority.port.identity().connection.0,
                publication: self
                    .authority
                    .transport
                    .as_ref()
                    .map(|(publication, _)| publication.clone()),
                policy: self.authority.directory.policy,
                grant_revision: self.authority.grant_revision,
                descriptors,
            },
            tools,
        })
    }
}

fn encoding_error(_: serde_json::Error) -> PortError {
    PortError::Protocol("could not encode agent tool binding".into())
}

impl AgentToolPort for BoundAgentTools {
    fn require_current(&self) -> Result<(), PortError> {
        self.current().then_some(()).ok_or(PortError::Revoked)
    }

    fn hello_agent_tools(&self, mut params: HelloParams) -> PortFuture<'_, HelloAck> {
        Box::pin(async move {
            if !self.current() {
                return Err(PortError::Revoked);
            }
            if params.wire_minor < TOOL_GATEWAY_WIRE_MINOR
                || !params.features.iter().any(|name| name == FEATURE)
                || !params
                    .requested_caps
                    .unwrap_or(ClientCaps::TOOL_CALL)
                    .tool_call
            {
                return Err(PortError::Denied("agent tools version required".into()));
            }
            params.features.clear();
            params.requested_caps = Some(ClientCaps::TOOL_CALL);
            let mut hello = self.authority.port.hello(params).await?;
            hello.features.push(FEATURE.into());
            self.negotiated.store(true, Ordering::Release);
            Ok(hello)
        })
    }

    fn list_scoped_tools(&self) -> PortFuture<'_, ScopedTools> {
        Box::pin(self.scoped_tools())
    }

    fn call_bound_tool(&self, params: BoundToolCall) -> PortFuture<'_, ToolCallResultFrame> {
        Box::pin(async move {
            let scoped = self.scoped_tools().await?;
            if !params.matches(&scoped.scope).map_err(encoding_error)?
                || params.call.parent_call_id.is_some()
                || !scoped
                    .tools
                    .iter()
                    .any(|tool| tool.name == params.call.tool_name)
            {
                return Err(PortError::Denied(
                    "agent tool binding changed or call is out of scope".into(),
                ));
            }
            let cancelled = self.reserve_call(&params.call.call_id)?;
            let admission = self.authority.clone();
            let call_cancelled = cancelled.clone();
            let authority = StandaloneToolAuthority::new(move || {
                !call_cancelled.load(Ordering::Acquire) && admission.current()
            });
            let result = self
                .authority
                .port
                .call_tool_with_authority(params.call, Some(authority))
                .await;
            if !self.current() {
                return Err(PortError::Revoked);
            }
            if cancelled.load(Ordering::Acquire) {
                return Err(PortError::Denied("agent tool call cancelled".into()));
            }
            Ok(result?)
        })
    }

    fn cancel_bound_tool(&self, params: ToolCancelParams) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.check()?;
            if self
                .authority
                .directory
                .agents
                .get(&self.authority.caller)
                .is_none_or(|agent| params.session_id != agent.enrollment.session)
            {
                return Err(PortError::NotFound);
            }
            self.record_cancel(&params.call_id)?;
            self.authority.port.cancel_scoped_tool(&params)?;
            Ok(())
        })
    }
}
