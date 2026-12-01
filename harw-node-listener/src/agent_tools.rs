//! R18 RemoteTools on an explicitly enabled, proved internal publication.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use harw_node_transport::UpgradedIo;
use harw_protocol::agent_tools::InternalToolPublication;
use harw_session_host::remote_agents::{BoundAgentTools, RemoteAgents};
use harw_session_ws::agent_proof::receive_runtime_proof;
use harw_session_ws::dispatch::Ports;
use harw_session_ws::{WebSocketStream, WsLimits, serve_connection_with};
use tokio::sync::watch;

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
                () = publication.retired() => return,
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
            let port = Arc::new(
                port.bind_internal_transport(binding, Arc::new(move || witness.is_live())),
            );
            let _retire_on_drop = RetireOnDrop(port.clone());
            let (retire, closed) = watch::channel(false);
            let serve = serve_connection_with(
                socket,
                Ports::agent_only(port.session_port(), port.clone()),
                WsLimits::default(),
                closed,
            );
            let check = async {
                let mut tick = tokio::time::interval(Duration::from_millis(250));
                loop {
                    tick.tick().await;
                    if !port.current() {
                        break;
                    }
                }
            };
            tokio::pin!(serve);
            tokio::select! {
                _ = &mut serve => return,
                () = publication.retired() => {},
                () = check => {},
            }
            port.retire();
            let _ = retire.send(true);
            let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
        })
    }
}

struct RetireOnDrop(Arc<BoundAgentTools>);

impl Drop for RetireOnDrop {
    fn drop(&mut self) {
        self.0.retire();
    }
}
