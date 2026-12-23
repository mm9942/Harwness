//! R18 ToolPort for one dedicated pinned read-only workspace session.

use std::collections::BTreeSet;
use std::future::Future;
use std::time::Duration;

use harw_node_transport::node_key_fingerprint;
use harw_onion::OnionLocator;
use harw_protocol::methods::{METHOD_TOOL_CALL, METHOD_TOOL_CANCEL, METHOD_TOOL_LIST};
use harw_protocol::session_wire::{
    TOOL_GATEWAY_WIRE_MINOR, ToolCallParams, ToolCallResultFrame, ToolCancelParams, ToolListParams,
    ToolListResult,
};
use harw_protocol::{
    ClientCaps, PortError, PortFuture, ResultTrust, ToolCallResult, ToolPlacement, ToolPort,
    ToolRefusal,
};
use harw_types::{NodeId, SessionId};

use crate::agent_tools::CallWindow;
use crate::conn::Effect;
use crate::{RemoteConnection, RemoteError};

const TOOL_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Exact peer and session supplied from the agent's own trusted configuration.
/// A session profile, alias or provider credential cannot select this route.
#[derive(Clone)]
pub struct AgentToolTarget {
    locator: OnionLocator,
    node: NodeId,
    public_key: Vec<u8>,
    fingerprint: [u8; 32],
    session: SessionId,
}

impl AgentToolTarget {
    /// Validate the independent listener pin before any dial.
    pub fn new(
        locator: OnionLocator,
        node: NodeId,
        public_key: Vec<u8>,
        session: SessionId,
    ) -> Result<Self, RemoteError> {
        let fingerprint = node_key_fingerprint(&public_key).ok_or(RemoteError::SourceIdentity)?;
        if node.as_str().trim().is_empty() || session.as_str().trim().is_empty() {
            return Err(RemoteError::State(
                "missing agent tool node or session".into(),
            ));
        }
        Ok(Self {
            locator,
            node,
            public_key,
            fingerprint,
            session,
        })
    }

    #[must_use]
    pub fn locator(&self) -> &OnionLocator {
        &self.locator
    }

    #[must_use]
    pub fn node(&self) -> &NodeId {
        &self.node
    }

    #[must_use]
    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }

    #[must_use]
    pub fn session(&self) -> &SessionId {
        &self.session
    }

    pub(crate) fn public_key(&self) -> &[u8] {
        &self.public_key
    }
}

/// One ToolPort with an exact session and peer. Pass it with that session to
/// the existing RemoteToolProvider to expose the server's granted tools.
///
/// Its callers open one connection per operation, so it has no renewal owner.
/// The age and traffic limits come from the wire connection. New calls are
/// refused unsent shortly before the age limit; listing and cancelling
/// continue. A call without an answer at a limit ends with a transport error,
/// its outcome is unknown, and nothing is sent again.
pub struct AgentToolConnection {
    wire: RemoteConnection,
    calls: CallWindow,
    node: NodeId,
    session: SessionId,
}

impl AgentToolConnection {
    pub(crate) fn from_wire(
        wire: RemoteConnection,
        target: &AgentToolTarget,
    ) -> Result<Self, PortError> {
        let hello = wire.hello_ack();
        if wire.authenticated_node() != Some(target.node())
            || hello.granted != ClientCaps::TOOL_CALL
            || hello.wire_minor < TOOL_GATEWAY_WIRE_MINOR
            || !hello.features.is_empty()
        {
            let error =
                PortError::Denied("dedicated R18 tool capability was not negotiated".into());
            wire.abort_transport_with(&error);
            return Err(error);
        }
        Ok(Self {
            wire,
            calls: CallWindow::open(),
            node: target.node.clone(),
            session: target.session.clone(),
        })
    }

    #[must_use]
    pub fn session(&self) -> &SessionId {
        &self.session
    }

    #[must_use]
    pub fn is_live(&self) -> bool {
        self.wire.require_live().is_ok()
    }

    /// Stop this connection and fail its outstanding requests.
    pub fn retire(&self) {
        self.wire.abort_transport_with(&PortError::Transport(
            "workspace agent connection retired".into(),
        ));
    }

    fn admit(&self, session: &SessionId) -> Result<(), PortError> {
        if session != &self.session {
            return Err(PortError::NotFound);
        }
        self.wire.require_live()
    }

    fn admits_placement(&self, placement: &ToolPlacement) -> bool {
        matches!(placement, ToolPlacement::Gateway { node }
            if node.as_deref().is_none_or(|node| node == self.node.as_str()))
    }

    fn invalid_reply(&self, message: &'static str) -> PortError {
        let error = PortError::Protocol(message.into());
        self.wire.abort_transport_with(&error);
        error
    }

    async fn bounded<T>(
        &self,
        call: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, PortError> {
        match tokio::time::timeout(TOOL_REQUEST_TIMEOUT, call).await {
            Ok(result) => result,
            Err(_) => {
                let error = PortError::Transport("workspace agent request deadline expired".into());
                self.wire.abort_transport_with(&error);
                Err(error)
            }
        }
    }
}

impl Drop for AgentToolConnection {
    fn drop(&mut self) {
        self.retire();
    }
}

impl ToolPort for AgentToolConnection {
    fn list_tools(&self, params: ToolListParams) -> PortFuture<'_, ToolListResult> {
        Box::pin(async move {
            self.admit(&params.session_id)?;
            let reply: ToolListResult = self
                .bounded(self.wire.call(METHOD_TOOL_LIST, &params, Effect::None))
                .await?;
            let mut names = BTreeSet::new();
            if !reply.tools.iter().all(|tool| {
                read_only_name(&tool.name)
                    && names.insert(tool.name.as_str())
                    && self.admits_placement(&tool.placement)
            }) {
                return Err(
                    self.invalid_reply("gateway supplied an invalid read-only tool descriptor")
                );
            }
            Ok(reply)
        })
    }

    fn call_tool(&self, params: ToolCallParams) -> PortFuture<'_, ToolCallResultFrame> {
        Box::pin(async move {
            self.admit(&params.session_id)?;
            if !read_only_name(&params.tool_name) {
                return Err(PortError::ToolRefused {
                    refusal: ToolRefusal::NotGranted,
                    detail: params.tool_name,
                });
            }
            self.calls.admit()?;
            let reply: ToolCallResultFrame = self
                .bounded(self.wire.call(METHOD_TOOL_CALL, &params, Effect::None))
                .await?;
            if reply.call_id != params.call_id
                || !self.admits_placement(&reply.placement)
                || (matches!(&reply.result, ToolCallResult::Success { .. })
                    && reply.trust != ResultTrust::Untrusted)
            {
                return Err(
                    self.invalid_reply("gateway supplied an invalid read-only tool receipt")
                );
            }
            Ok(reply)
        })
    }

    fn cancel_tool(&self, params: ToolCancelParams) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.admit(&params.session_id)?;
            self.bounded(self.wire.call(METHOD_TOOL_CANCEL, &params, Effect::None))
                .await
        })
    }
}

fn read_only_name(name: &str) -> bool {
    matches!(name, "fs.read" | "fs.list")
}
