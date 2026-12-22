//! Native Android role publisher and protected outbound carrier assembly.
//! The application supplies the independently authorised HubStore and trust.

use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use harw_cloud_gateway::fleet::{
    FleetTrust, HubBinding, HubStore, PeerBinding, ProtectedFleetHub, ProtectedFleetOwnerClient,
    ProtectedFleetOwnerConfig, SurrenderVerifier, launch_fleet_onion_protected,
    launch_fleet_onion_protected_owned,
};
use harw_node_transport::NodeVerifier;
use harw_onion::{
    AcceptLimits, OnionError, OnionLocator, OnionServerConfig, ProtectedOnionNetwork,
    ProtectedOnionPublisher, rotation::LocatorGeneration,
};

use crate::{
    FleetHubRoleInputs, MobileFleetHubCustody, MobileFleetHubCustodyError, MobileFleetHubKeyPin,
    MobileFleetHubKeyState,
};

mod local_identity;
pub(crate) mod network;
pub(crate) mod owner;
mod rotation;

pub use local_identity::{MobileFleetHubCandidate, MobileFleetLocalIdentityError};
pub use owner::{
    MobileFleetHubAddress, MobileFleetHubAddressPhase, MobileFleetHubOrigin, MobileFleetHubOwner,
    MobileFleetHubOwnerError, MobileFleetHubPhase, MobileFleetHubReview, MobileFleetHubReviewKind,
    MobileFleetHubSavedReceipts, MobileFleetHubStart, MobileFleetHubStatus, MobileFleetHubWorker,
    MobileFleetWorkerProof, validate_fleet_hub_origin, validate_fleet_worker_session_profile,
};
pub use rotation::MobileFleetHubAddressKey;

/// The app's fixed role identity and its saved Onion service. This does not
/// create a grant, prepare the fleet journal, publish keys or start Arti.
pub struct BoundAndroidFleetPublisher {
    role: FleetHubRoleInputs,
    pin: MobileFleetHubKeyPin,
    binding: PeerBinding,
    surrender: SurrenderVerifier,
    custody: Arc<MobileFleetHubCustody>,
    config: OnionServerConfig,
    locator_generation: LocatorGeneration,
}

#[derive(Debug, thiserror::Error)]
pub enum AndroidFleetPublisherError {
    #[error(transparent)]
    Custody(#[from] MobileFleetHubCustodyError),
    #[error(transparent)]
    Onion(#[from] OnionError),
}

impl BoundAndroidFleetPublisher {
    /// Called only from the native role-owner composition, with the path
    /// provided by Android Context.noBackupFilesDir and independent pins.
    pub fn bind(
        custody: Arc<MobileFleetHubCustody>,
        binding: &PeerBinding,
        surrender: &SurrenderVerifier,
        no_backup_root: &Path,
        locator_generation: LocatorGeneration,
    ) -> Result<Self, AndroidFleetPublisherError> {
        let role = custody.bind_candidate_keys(binding, surrender)?;
        let pin = stored_pin(&custody)?;
        let locator: OnionLocator = binding.onion.parse()?;
        let root = role_service_root(no_backup_root)?;
        let mut config = local_identity::service_config(&root);
        config.virtual_port = locator.port();
        config.expected_locator = Some(locator);
        Ok(Self {
            role,
            pin,
            binding: binding.clone(),
            surrender: surrender.clone(),
            custody,
            config,
            locator_generation,
        })
    }

    /// Publish one retained generation of this Hub's signed address chain. The
    /// paired binding stays the identity of the role. Two generations can run
    /// together, so each one gets half of the accept limits from the start.
    fn on_route(mut self, route: rotation::Route) -> Self {
        self.config = local_identity::service_config(&route.directory);
        self.config.virtual_port = route.locator.port();
        self.config.expected_locator = Some(route.locator);
        self.config.limits = shared_limits(self.config.limits);
        self.locator_generation = route.generation;
        self
    }

    /// Compose the existing Fleet Hub with the role's protected transport.
    /// The caller owns the returned lease. Network changes retire this one
    /// launch and require an independently authorised explicit replacement.
    pub async fn launch(
        self,
        store: HubStore,
        trust: Arc<dyn FleetTrust>,
        predecessor: Option<HubBinding>,
        verifier: Arc<dyn NodeVerifier>,
    ) -> Result<ProtectedOnionPublisher, AndroidFleetPublisherError> {
        self.check_pin()?;
        if store.local() != &self.binding
            || !trust.surrender_verifier(&self.binding).is_some_and(|pin| {
                pin.version() == self.surrender.version()
                    && pin.public_key() == self.surrender.public_key()
            })
        {
            return Err(MobileFleetHubCustodyError::PinMismatch.into());
        }
        let network = network::current()?;
        let publisher = launch_fleet_onion_protected(
            ProtectedFleetHub {
                store,
                role: self.role.local.clone(),
                trust,
                predecessor,
                surrender: self.role.surrender.clone(),
            },
            self.config.clone(),
            self.locator_generation,
            verifier,
            network,
        )
        .await?;
        if let Err(error) = self.check_pin() {
            publisher.stop_and_join().await?;
            return Err(error.into());
        }
        Ok(publisher)
    }

    fn check_pin(&self) -> Result<(), MobileFleetHubCustodyError> {
        if stored_pin(&self.custody)? != self.pin {
            return Err(MobileFleetHubCustodyError::PinMismatch);
        }
        Ok(())
    }

    async fn launch_owned(
        self,
        store: HubStore,
        trust: Arc<owner::authority::Trust>,
        predecessor: HubBinding,
        phone: harw_node_transport::LocalNode,
        predecessor_identity: harw_node_transport::NodeIdentity,
        network: ProtectedOnionNetwork,
    ) -> Result<(ProtectedOnionPublisher, ProtectedFleetOwnerClient), AndroidFleetPublisherError>
    {
        self.check_pin()?;
        if store.local() != &self.binding {
            return Err(MobileFleetHubCustodyError::PinMismatch.into());
        }
        let select = trust.clone();
        let phone_identity = phone.identity.clone();
        let verifier = Arc::new(move || select.pinned_verifier(&phone_identity));
        let mounted = launch_fleet_onion_protected_owned(
            ProtectedFleetHub {
                store,
                role: self.role.local.clone(),
                trust,
                predecessor: Some(predecessor),
                surrender: self.role.surrender.clone(),
            },
            self.config.clone(),
            self.locator_generation,
            verifier,
            network,
            ProtectedFleetOwnerConfig {
                phone,
                predecessor: predecessor_identity,
            },
        )
        .await?;
        if let Err(error) = self.check_pin() {
            mounted.0.stop_and_join().await?;
            return Err(error.into());
        }
        Ok(mounted)
    }
}

fn shared_limits(limits: AcceptLimits) -> AcceptLimits {
    AcceptLimits {
        max_circuits: limits.max_circuits / 2,
        max_streams: limits.max_streams / 2,
        ..limits
    }
}

fn stored_pin(
    custody: &MobileFleetHubCustody,
) -> Result<MobileFleetHubKeyPin, MobileFleetHubCustodyError> {
    match custody.key_state()? {
        MobileFleetHubKeyState::KeysStored { preparation } => Ok(preparation.pin),
        MobileFleetHubKeyState::Empty => Err(MobileFleetHubCustodyError::NotPrepared),
        MobileFleetHubKeyState::Retired {
            cause: crate::MobileFleetHubKeyRetirement::KeyLost,
            ..
        } => Err(MobileFleetHubCustodyError::KeyLost),
        MobileFleetHubKeyState::Retired { .. } => Err(MobileFleetHubCustodyError::Retired),
    }
}

fn role_service_root(no_backup_root: &Path) -> Result<PathBuf, OnionError> {
    if !no_backup_root.is_absolute()
        || no_backup_root
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(OnionError::Identity("invalid Android role storage root"));
    }
    let role = no_backup_root.join(local_identity::ROLE);
    let onion = role.join(local_identity::GENESIS);
    let state = onion.join("state");
    // The role's directories are already provisioned with its isolated
    // service; launch does not create missing identity state or follow links.
    for directory in [
        no_backup_root,
        role.as_path(),
        onion.as_path(),
        state.as_path(),
    ] {
        if !std::fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.is_dir()) {
            return Err(OnionError::Identity(
                "isolated Android role storage is unavailable",
            ));
        }
    }
    let cache = onion.join("cache");
    match std::fs::symlink_metadata(cache) {
        Ok(metadata) if metadata.is_dir() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => return Err(OnionError::Identity("invalid Android role cache")),
    }
    Ok(onion)
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use super::*;

    #[test]
    fn only_a_hub_with_an_address_key_shares_its_accept_limits() {
        let usual = local_identity::service_config(Path::new("/role/onion")).limits;
        assert_eq!(usual, AcceptLimits::default());
        assert_eq!((usual.max_circuits, usual.max_streams), (64, 64));
        let shared = shared_limits(usual);
        assert_eq!((shared.max_circuits, shared.max_streams), (32, 32));
        assert_eq!(
            shared.max_streams_per_circuit,
            usual.max_streams_per_circuit
        );
    }

    #[test]
    fn publisher_requires_existing_isolated_role_state_without_a_chat_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let root = home.path().join("no_backup");
        let role = root.join("fleet-hub-role-v1");
        let chat = home.path().join("chat");
        fs::create_dir_all(chat.join("state"))?;
        fs::create_dir_all(&role)?;
        assert!(matches!(
            role_service_root(&root),
            Err(OnionError::Identity(_))
        ));
        symlink(&chat, role.join("onion"))?;
        assert!(matches!(
            role_service_root(&root),
            Err(OnionError::Identity(_))
        ));

        fs::remove_file(role.join("onion"))?;
        fs::create_dir_all(role.join("onion/state"))?;
        assert_eq!(role_service_root(&root)?, role.join("onion"));
        assert!(!role.join("onion/cache").exists());
        Ok(())
    }
}
