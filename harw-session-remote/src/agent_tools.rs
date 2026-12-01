//! Client-side RemoteTools port from the dedicated authenticated internal probe.

use std::time::Duration;

use harw_protocol::agent_tools::{
    self, AgentToolPort, BoundToolCall, InternalToolPublication, RUNTIME_PROOF_BYTES, ScopedTools,
};
use harw_protocol::session_port::{PortError, PortFuture};
use harw_protocol::session_wire::{
    ClientCaps, HelloAck, HelloParams, ToolCallResultFrame, ToolCancelParams,
};
use harw_types::NodeId;

use crate::conn::{Effect, start};
use crate::internal::InternalConnection;
use crate::{
    ConnectCancellation, ConnectFailure, ConnectFailureKind, ConnectOptions, ConnectStage,
    RemoteConnection,
};

const TOOL_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// One pinned internal WebSocket with runtime proof and scoped hello complete.
pub struct AgentToolConnection {
    wire: RemoteConnection,
    node: NodeId,
    node_key: [u8; 32],
    publication: InternalToolPublication,
}

impl AgentToolConnection {
    pub async fn connect(
        connection: InternalConnection,
        proof: &[u8; RUNTIME_PROOF_BYTES],
        cancel: &ConnectCancellation,
    ) -> Result<Self, ConnectFailure> {
        let node = connection.profile().node().clone();
        let node_key = connection.profile().key_fingerprint();
        let publication = InternalToolPublication {
            service: connection.profile().service().as_str().to_owned(),
            generation: connection.publication_generation(),
            locator_generation: connection.profile().locator().generation().get(),
        };
        let mut socket = connection.upgrade_remote_tools(cancel).await?;
        let authenticate = async {
            if !harw_session_ws::agent_proof::send_runtime_proof(&mut socket, proof).await {
                return Err(PortError::Transport(
                    "private agent runtime proof could not be sent".into(),
                ));
            }
            let mut options = ConnectOptions::new("Harwness standalone tool runtime");
            options.requested_caps = Some(ClientCaps::TOOL_CALL);
            options.features.push(agent_tools::FEATURE.to_owned());
            start(socket, &options, Some(node.clone()), false).await
        };
        let stage = ConnectStage::SessionHello;
        let wire = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ConnectFailure::new(stage, ConnectFailureKind::Cancelled)),
            answer = tokio::time::timeout(Duration::from_secs(10), authenticate) => {
                answer.map_err(|_| ConnectFailure::new(stage, ConnectFailureKind::Timeout))?
                    .map_err(|error| ConnectFailure::new(stage, match error {
                        PortError::Revoked => ConnectFailureKind::AuthorityRevoked,
                        PortError::Denied(_) => ConnectFailureKind::AuthorityDenied,
                        PortError::Transport(_) => ConnectFailureKind::Unavailable,
                        _ => ConnectFailureKind::Protocol,
                    }))?
            }
        };
        let hello = wire.hello_ack();
        if hello.granted != ClientCaps::TOOL_CALL
            || hello.features.as_slice() != [agent_tools::FEATURE]
            || hello.wire_minor < harw_protocol::session_wire::TOOL_GATEWAY_WIRE_MINOR
        {
            wire.abort_transport();
            return Err(ConnectFailure::new(
                stage,
                ConnectFailureKind::AuthorityDenied,
            ));
        }
        Ok(Self {
            wire,
            node,
            node_key,
            publication,
        })
    }

    #[must_use]
    pub fn node(&self) -> &NodeId {
        &self.node
    }

    #[must_use]
    pub fn node_key(&self) -> [u8; 32] {
        self.node_key
    }

    #[must_use]
    pub fn publication(&self) -> &InternalToolPublication {
        &self.publication
    }

    #[must_use]
    pub fn host_epoch(&self) -> u64 {
        self.wire.hello_ack().host_epoch
    }

    async fn bounded<T>(
        &self,
        future: impl std::future::Future<Output = Result<T, PortError>>,
    ) -> Result<T, PortError> {
        match tokio::time::timeout(TOOL_REQUEST_TIMEOUT, future).await {
            Ok(result) => result,
            Err(_) => {
                self.wire.abort_transport();
                Err(PortError::Transport(
                    "agent tool request deadline expired".into(),
                ))
            }
        }
    }
}

impl Drop for AgentToolConnection {
    fn drop(&mut self) {
        self.wire.abort_transport();
    }
}

impl AgentToolPort for AgentToolConnection {
    fn require_current(&self) -> Result<(), PortError> {
        self.wire.require_live()
    }

    fn hello_agent_tools(&self, _: HelloParams) -> PortFuture<'_, HelloAck> {
        Box::pin(async {
            Err(PortError::Protocol(
                "agent tool connection already negotiated".into(),
            ))
        })
    }

    fn list_scoped_tools(&self) -> PortFuture<'_, ScopedTools> {
        Box::pin(self.bounded(self.wire.call(agent_tools::LIST, &(), Effect::None)))
    }

    fn call_bound_tool(&self, params: BoundToolCall) -> PortFuture<'_, ToolCallResultFrame> {
        Box::pin(async move {
            self.bounded(self.wire.call(agent_tools::CALL, &params, Effect::None))
                .await
        })
    }

    fn cancel_bound_tool(&self, params: ToolCancelParams) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.bounded(self.wire.call(agent_tools::CANCEL, &params, Effect::None))
                .await
        })
    }
}
