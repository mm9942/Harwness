//! Role-owned Android publisher assembly. The application must independently
//! build the authorised FleetRuntime with its current grants and HubStore.

use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use harw_cloud_gateway::fleet::{
    FleetRuntime, PeerBinding, SurrenderSigner, SurrenderVerifier, launch_fleet_onion_protected,
};
use harw_node_transport::{LocalNode, NodeVerifier};
use harw_onion::{
    OnionError, OnionLocator, OnionServerConfig, ProtectedOnionPublisher,
    rotation::LocatorGeneration,
};

use crate::{
    FleetHubRoleInputs, MobileFleetHubCustody, MobileFleetHubCustodyError, MobileFleetHubKeyPin,
    MobileFleetHubKeyState,
};

pub(crate) mod network;

/// The app's fixed role identity and its saved Onion service. This does not
/// create a grant, prepare the fleet journal, publish keys or start Arti.
pub struct BoundAndroidFleetPublisher {
    role: FleetHubRoleInputs,
    pin: MobileFleetHubKeyPin,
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
        let mut config = OnionServerConfig::new(root.join("state"), root.join("cache"));
        config.nickname = "harw-fleet-hub".into();
        config.virtual_port = locator.port();
        config.expected_locator = Some(locator);
        Ok(Self {
            role,
            pin,
            custody,
            config,
            locator_generation,
        })
    }

    /// The exact signer instance must be used by the independently authorised
    /// FleetRuntime's dialer, even when other role keys have the same schema.
    pub fn local_role(&self) -> LocalNode {
        self.role.local.clone()
    }

    pub fn surrender_signer(&self) -> Arc<dyn SurrenderSigner> {
        self.role.surrender.clone()
    }

    /// The caller owns the verified runtime and closes this handle on role
    /// withdrawal. Network changes close it independently and do not relaunch.
    pub async fn launch(
        self,
        runtime: Arc<FleetRuntime>,
        verifier: Arc<dyn NodeVerifier>,
    ) -> Result<ProtectedOnionPublisher, AndroidFleetPublisherError> {
        self.check_pin()?;
        let network = network::current()?;
        let publisher = launch_fleet_onion_protected(
            runtime,
            &self.role.local,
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
    let role = no_backup_root.join("fleet-hub-role-v1");
    let onion = role.join("onion");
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
