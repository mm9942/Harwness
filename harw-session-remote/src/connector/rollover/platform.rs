use harw_node_transport::{LocalNode, NodeVerifier};
use harw_onion::{OnionClient, OnionLocator, OnionStream, ProtectedOnionClient};

use super::*;
use crate::channel_manager::ChannelManager;
use crate::{ChannelLiveness, ConnectFailure, ConnectFailureKind, OnionConnectBudgets};

/// The existing Arti owner selected by an authenticated platform route.
/// A protected owner has no physical or direct fallback.
#[derive(Clone)]
pub enum PlatformOnionNetwork {
    Physical(Arc<OnionClient>),
    Protected(Arc<ProtectedOnionClient>),
}

/// A route binding supplied by the platform network owner before dialing.
/// The platform's channel manager and network lifetime remain authoritative.
#[derive(Clone)]
pub struct PlatformRolloverCarrier(Arc<Mutex<Option<NetworkBinding>>>);

#[derive(Clone)]
struct NetworkBinding {
    generation: NonZeroU64,
    lifetime: ChannelLiveness,
    network: PlatformOnionNetwork,
}

impl PlatformRolloverCarrier {
    /// Mount the verified route journal onto the platform's existing channel manager.
    pub fn mount(
        path: &std::path::Path,
        enrollment: RolloverEnrollment,
        checkpoints: Arc<dyn crate::rollover::CheckpointOwner>,
        mode: crate::rollover::PinMount,
        local: LocalNode,
        verifier: Arc<dyn NodeVerifier>,
        channels: ChannelManager<RemoteConnection>,
        budgets: OnionConnectBudgets,
    ) -> Result<(Self, crate::rollover::MountedRollover)> {
        let handle = Self(Arc::new(Mutex::new(None)));
        let carrier = RolloverCarrier {
            node: crate::DirectConnector::new(local, verifier),
            budgets,
            channels,
            onion: OnionCarrier::Platform(handle.clone()),
        };
        let mounted =
            crate::rollover::MountedRollover::mount(carrier, path, enrollment, checkpoints, mode)?;
        Ok((handle, mounted))
    }

    /// Install the exact carrier for this platform's current network generation.
    /// Once selected a generation cannot be reassigned to a different Arti owner.
    pub fn bind(
        &self,
        generation: NonZeroU64,
        network: PlatformOnionNetwork,
        lifetime: ChannelLiveness,
    ) -> Result<()> {
        if lifetime.is_retired() {
            return Err(RolloverError::Stale);
        }
        let mut current = self.0.lock().map_err(|_| RolloverError::Unsupported)?;
        if let Some(previous) = current.as_ref() {
            if previous.generation > generation {
                return Err(RolloverError::Stale);
            }
            if previous.generation == generation {
                let same = match (&previous.network, &network) {
                    (
                        PlatformOnionNetwork::Physical(active),
                        PlatformOnionNetwork::Physical(selected),
                    ) => Arc::ptr_eq(active, selected),
                    (
                        PlatformOnionNetwork::Protected(active),
                        PlatformOnionNetwork::Protected(selected),
                    ) => Arc::ptr_eq(active, selected),
                    _ => false,
                };
                if !same || previous.lifetime.is_retired() {
                    return Err(RolloverError::Stale);
                }
                return Ok(());
            }
        }
        *current = Some(NetworkBinding {
            generation,
            lifetime,
            network,
        });
        Ok(())
    }

    pub(super) fn current(&self, generation: NonZeroU64) -> Result<()> {
        self.binding(generation).map(|_| ())
    }

    fn binding(&self, generation: NonZeroU64) -> Result<NetworkBinding> {
        self.0
            .lock()
            .map_err(|_| RolloverError::Unsupported)?
            .as_ref()
            .filter(|binding| binding.generation == generation && !binding.lifetime.is_retired())
            .cloned()
            .ok_or(RolloverError::Stale)
    }

    pub(super) async fn dial(
        &self,
        target: &OnionLocator,
        isolation: IsolationScope,
        budgets: OnionConnectBudgets,
        deadline: Instant,
        generation: NonZeroU64,
    ) -> std::result::Result<OnionStream, ConnectFailure> {
        let stale = || ConnectFailure::new(ConnectStage::Dial, ConnectFailureKind::Cancelled);
        let NetworkBinding {
            lifetime, network, ..
        } = self.binding(generation).map_err(|_| stale())?;
        let dial = async {
            match network {
                PlatformOnionNetwork::Physical(client) => {
                    Box::pin(client.dial_isolated_retaining_client_before(
                        target,
                        isolation,
                        budgets.bootstrap,
                        budgets.dial,
                        deadline,
                    ))
                    .await
                }
                PlatformOnionNetwork::Protected(client) => {
                    Box::pin(client.dial_hub_isolated_before(
                        target,
                        isolation,
                        budgets.bootstrap,
                        budgets.dial,
                        deadline,
                    ))
                    .await
                }
            }
        };
        let io = tokio::select! {
            biased;
            () = lifetime.retired() => return Err(stale()),
            io = dial => io.map_err(crate::ConnectFailure::from_onion)?,
        };
        self.current(generation).map_err(|_| stale())?;
        Ok(Box::pin(FencedStream::new(io, lifetime, ())))
    }
}
