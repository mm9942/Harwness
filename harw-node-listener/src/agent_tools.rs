//! R18 RemoteTools on an explicitly enabled, proved internal publication.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use harw_node_transport::UpgradedIo;
use harw_protocol::agent_tools::{self, InternalToolPublication};
use harw_session_host::remote_agents::{BoundAgentTools, RemoteAgents};
use harw_session_ws::agent_proof::receive_runtime_proof;
use harw_session_ws::codec::CloseReason;
use harw_session_ws::conn::{ConnectionAdmission, serve_admitted_scoped_connection_until};
use harw_session_ws::dispatch::{Ports, is_hello};
use harw_session_ws::limits::RenewalLimits;
use harw_session_ws::{WebSocketStream, WsLimits};

use crate::internal::{InternalPeerAdmission, InternalRemoteToolsHandler};

/// The agent-tools application mounted only by explicit internal composition.
pub struct RemoteToolsHandler {
    agents: Arc<RemoteAgents>,
}

impl RemoteToolsHandler {
    #[must_use]
    pub fn new(agents: Arc<RemoteAgents>) -> Self {
        Self { agents }
    }
}

impl InternalRemoteToolsHandler for RemoteToolsHandler {
    fn serve(
        &self,
        admission: InternalPeerAdmission,
        mut socket: WebSocketStream<UpgradedIo>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if !self
                .agents
                .matches_destination(admission.local_node_id(), admission.local_key_fingerprint())
            {
                return;
            }
            let publication = admission.publication().clone();
            let proof = tokio::select! {
                biased;
                _ = admission.retired() => return,
                proof = receive_runtime_proof(&mut socket) => proof,
            };
            let Some(proof) = proof else { return };
            if !admission.is_live() {
                return;
            }
            let Ok(port) =
                self.agents
                    .admit(admission.node_id(), admission.key_fingerprint(), &proof)
            else {
                return;
            };
            drop(proof);
            let witness = Arc::new(admission);
            let binding = InternalToolPublication {
                service: publication.service_id().as_str().to_owned(),
                generation: publication.generation(),
                locator_generation: publication.locator_generation().get(),
            };
            let transport = witness.clone();
            let port = Arc::new(
                port.bind_internal_transport(binding, Arc::new(move || transport.is_live())),
            );
            let _retire_on_drop = RetireOnDrop(port.clone());
            let authority = Arc::new(RemoteToolsAdmission {
                transport: witness,
                tools: port.clone(),
            });
            serve_admitted_scoped_connection_until(
                socket,
                Ports::agent_only(port.session_port(), port),
                // Ends a client that never opens a fresh connection.
                WsLimits {
                    renewal: Some(RenewalLimits::DEFAULT),
                    ..WsLimits::default()
                },
                authority,
                |method| {
                    is_hello(method)
                        || matches!(
                            method,
                            agent_tools::LIST | agent_tools::CALL | agent_tools::CANCEL
                        )
                },
            )
            .await;
        })
    }
}

struct RemoteToolsAdmission {
    transport: Arc<InternalPeerAdmission>,
    tools: Arc<BoundAgentTools>,
}

impl ConnectionAdmission for RemoteToolsAdmission {
    fn admit_request(&self) -> Result<(), CloseReason> {
        self.tools
            .current()
            .then_some(())
            .ok_or(CloseReason::Revoked)
    }

    fn admit_reply(&self) -> Result<(), CloseReason> {
        self.admit_request()
    }

    fn retired(&self) -> Pin<Box<dyn Future<Output = CloseReason> + Send + '_>> {
        Box::pin(async move {
            let find_retirement = async {
                let mut tick = tokio::time::interval(Duration::from_millis(250));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    if let Err(reason) = self.admit_request() {
                        return reason;
                    }
                }
            };
            tokio::select! {
                biased;
                reason = self.transport.retired() => reason,
                reason = find_retirement => reason,
            }
        })
    }
}

struct RetireOnDrop(Arc<BoundAgentTools>);

impl Drop for RetireOnDrop {
    fn drop(&mut self) {
        self.0.retire();
    }
}
