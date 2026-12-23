//! Test-only access to the normal signed observer/floor bootstrap with
//! a fixture-enrolled NodeTransport signer.

use super::*;
use harw_cloud_gateway::owner_ingress::ManagedStatusSource;

pub(crate) struct FixtureSelection<'a> {
    pub root: &'a Path,
    pub config: serde_json::Value,
    pub hub_locator: &'a OnionLocator,
    pub hub: &'a LocalNode,
    pub tor: &'a OnionClient,
    pub node: NodeIdentity,
    pub process_pin: &'a DestinationProcessKeyPin,
}

impl FixtureSelection<'_> {
    pub(crate) async fn select(
        self,
    ) -> Result<(ConfiguredOwnerDirectLink, Arc<dyn ManagedStatusSource>), String> {
        let config: managed_observer::ConfiguredObserver =
            serde_json::from_value(self.config).map_err(|error| error.to_string())?;
        let root = self.root;
        let home = root.join("fixture-hub-home");
        let owner_directory = root.join("fixture-owners");
        let observe_directory = root.join("fixture-hub-observe");
        let onion = ConfiguredOnion {
            locator: self.hub_locator.to_string(),
            service_state: root.join("fixture-hub-tor/state"),
            service_cache: root.join("fixture-hub-tor/cache"),
            outbound_state: root.join("fixture-proof-tor/state"),
            outbound_cache: root.join("fixture-proof-tor/cache"),
        };
        for path in [
            &home,
            &observe_directory,
            &onion.service_state,
            &onion.service_cache,
            &onion.outbound_state,
            &onion.outbound_cache,
        ] {
            crate::session_serve::private_dir(path).map_err(|error| error.to_string())?;
        }
        let context = managed_observer::LinkContext {
            hub_locator: self.hub_locator,
            local: self.hub,
            tor: self.tor,
            home: &home,
            onion: &onion,
            owner_directory: &owner_directory,
            observe_directory: &observe_directory,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(60),
        };
        let selected = config
            .select(&context, self.node, self.process_pin, &mut BTreeSet::new())
            .await
            .map_err(|refusal| refusal.message)?;
        Ok((selected.link, selected.status))
    }
}
