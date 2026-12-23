//! Client-side RemoteTools port from the dedicated authenticated internal probe.

use std::time::Duration;

use harw_protocol::agent_tools::{
    self, AgentToolPort, BoundToolCall, InternalToolPublication, RUNTIME_PROOF_BYTES, ScopedTools,
};
use harw_protocol::session_port::{PortError, PortFuture};
use harw_protocol::session_wire::{
    ClientCaps, HelloAck, HelloParams, ToolCallResultFrame, ToolCancelParams,
};
use harw_session_ws::limits::RenewalLimits;
use harw_types::NodeId;
use tokio::time::Instant;

use crate::conn::{Effect, start};
use crate::internal::InternalConnection;
use crate::{
    ConnectCancellation, ConnectFailure, ConnectFailureKind, ConnectOptions, ConnectStage,
    RemoteConnection,
};

const TOOL_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// No new call starts in the last two minutes, so a running one can finish.
const LAST_CALL_AGE: Duration = Duration::from_secs(RenewalLimits::DEFAULT.max_age.as_secs() - 120);

/// The time in which one connection still accepts new tool calls.
pub(crate) struct CallWindow(Instant);

impl CallWindow {
    pub(crate) fn open() -> Self {
        Self(Instant::now() + LAST_CALL_AGE)
    }

    /// `Denied` states that the call was not sent.
    pub(crate) fn admit(&self) -> Result<(), PortError> {
        if Instant::now() < self.0 {
            return Ok(());
        }
        Err(PortError::Denied(
            "agent tool connection is close to its age limit; this call was not sent; \
             open a new connection"
                .into(),
        ))
    }
}

/// One pinned internal WebSocket with runtime proof and scoped hello complete.
///
/// It has no transparent successor. Every call is bound to the scope of this
/// exact connection, and a new connection needs its own runtime proof, which is
/// not kept here. The owner therefore admits a fresh connection when
/// [`Self::wait_for_renewal`] resolves and lets this one finish.
///
/// New calls are refused unsent in the last two minutes before the age limit;
/// listing and cancelling continue. That window covers the age only, not the
/// traffic limit. A call without an answer at the hard limit ends with a
/// transport error. Whether the peer executed it is then unknown, and it is
/// never sent again.
pub struct AgentToolConnection {
    wire: RemoteConnection,
    calls: CallWindow,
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
        let calls = CallWindow::open();
        let authenticate = async {
            if !harw_session_ws::agent_proof::send_runtime_proof(&mut socket, proof).await {
                return Err(PortError::Transport(
                    "private agent runtime proof could not be sent".into(),
                ));
            }
            let mut options = ConnectOptions::new("Harwness standalone tool runtime");
            options.requested_caps = Some(ClientCaps::TOOL_CALL);
            options.features.push(agent_tools::FEATURE.to_owned());
            options.limits.renewal = Some(RenewalLimits::DEFAULT);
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
            calls,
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

    /// Wait until the owner should admit a fresh connection with its own
    /// runtime proof. This one stays usable for its running calls and is never
    /// replaced in place.
    pub async fn wait_for_renewal(&self) {
        self.wire.wait_for_renewal().await;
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
            self.calls.admit()?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn new_calls_stop_unsent_before_the_age_limit() {
        let calls = CallWindow::open();
        assert!(calls.admit().is_ok());
        tokio::time::advance(LAST_CALL_AGE - Duration::from_secs(1)).await;
        assert!(calls.admit().is_ok());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(matches!(calls.admit(), Err(PortError::Denied(_))));
        assert!(LAST_CALL_AGE + TOOL_REQUEST_TIMEOUT < RenewalLimits::DEFAULT.max_age);
    }
}
