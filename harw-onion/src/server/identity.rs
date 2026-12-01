//! Persistent identity verification before Arti publishes an Onion descriptor.

use safelog::DisplayRedacted;
use tor_hsservice::OnionServiceConfig;

use super::OnionServerConfig;
use crate::client::runtime::{ArtiClient, client_config};
use crate::{OnionError, OnionLocator};

pub(super) fn verify_before_launch(
    config: &OnionServerConfig,
    service_config: &OnionServiceConfig,
) -> Result<(), OnionError> {
    let Some(expected) = &config.expected_locator else {
        return Ok(());
    };
    let actual = stored(config, service_config)?
        .ok_or(OnionError::Identity("stored Onion identity is unavailable"))?;
    require_match(expected, &actual)
}

pub(super) fn stored(
    config: &OnionServerConfig,
    service_config: &OnionServiceConfig,
) -> Result<Option<OnionLocator>, OnionError> {
    let tor_config = client_config(&config.state_dir, &config.cache_dir)?;
    let service = ArtiClient::create_onion_service(&tor_config, service_config.clone())
        .map_err(|_| OnionError::Identity("could not read the Onion keystore"))?;
    service
        .onion_address()
        .map(|identity| {
            OnionLocator::new(
                &identity.display_unredacted().to_string(),
                config.virtual_port,
            )
        })
        .transpose()
}

pub(super) fn provision(
    config: &OnionServerConfig,
    service_config: &OnionServiceConfig,
) -> Result<OnionLocator, OnionError> {
    let tor_config = client_config(&config.state_dir, &config.cache_dir)?;
    let service = ArtiClient::create_onion_service(&tor_config, service_config.clone())
        .map_err(|_| OnionError::Identity("could not open the Onion keystore"))?;
    if service.onion_address().is_some() {
        return Err(OnionError::Identity("Onion identity already exists"));
    }
    let identity = service
        .generate_identity_key(Default::default())
        .map_err(|_| OnionError::Identity("could not create the Onion identity"))?;
    OnionLocator::new(
        &identity.display_unredacted().to_string(),
        config.virtual_port,
    )
}

pub(super) fn require_match(
    expected: &OnionLocator,
    actual: &OnionLocator,
) -> Result<(), OnionError> {
    if expected != actual {
        return Err(OnionError::Identity(
            "loaded onion key does not match the stored locator",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_existing_identity_without_bootstrapping() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let mut config = OnionServerConfig::new(dir.path().join("state"), dir.path().join("cache"));
        let tor = client_config(&config.state_dir, &config.cache_dir)?;
        let service = super::super::service_config(&config)?;
        config.expected_locator =
            Some("2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".parse()?);
        assert!(matches!(
            verify_before_launch(&config, &service),
            Err(OnionError::Identity(_))
        ));
        let unlaunched = ArtiClient::create_onion_service(&tor, service.clone())?;
        let generated = unlaunched.generate_identity_key(Default::default())?;
        assert!(matches!(
            verify_before_launch(&config, &service),
            Err(OnionError::Identity(_))
        ));
        config.expected_locator = Some(OnionLocator::new(
            &generated.display_unredacted().to_string(),
            config.virtual_port,
        )?);
        verify_before_launch(&config, &service)?;
        Ok(())
    }
}
