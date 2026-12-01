//! Fixed enrollment and route for the fullscreen hosted chat client.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_node_transport::{LocalNode, NodeVerifier, TranscriptWrappedVerifier};
use harw_protocol::session_wire::features;
use harw_protocol::{ClientCaps, PortError, PortFuture, SessionPort};
use harw_session_remote::{
    ConnectCancellation, ConnectFailure, ConnectOptions, NodeEndpoint, RemotePort,
    connect_pinned_direct,
};
use harw_tui::hosted::HostedConnector;
use harw_types::NodeId;

use super::{
    NodeCustodyConfig, NodeRoute, Target, alias_store, load_node_identity, target_from_record,
};

pub(super) struct PinnedSource {
    home: PathBuf,
    profile: String,
    pins_path: PathBuf,
    target: Target,
    alias: String,
    node: NodeId,
    pin: String,
    custody: NodeCustodyConfig,
    local_key: Vec<u8>,
    dialer: Dialer,
}

enum Dialer {
    Direct {
        endpoint: String,
        local: LocalNode,
        verifier: Arc<dyn NodeVerifier>,
    },
    #[cfg(any(
        feature = "onion",
        feature = "eop-client",
        feature = "onion-terminal-client",
        all(unix, feature = "onion-operator-command-client")
    ))]
    Onion {
        locator: harw_session_remote::OnionLocator,
        connector: Box<harw_session_remote::OnionConnector>,
    },
}

impl PinnedSource {
    pub(super) async fn load(home: PathBuf, target: Target) -> Result<Self, String> {
        let Target::Node {
            alias,
            endpoint,
            expected_node,
            route,
        } = &target
        else {
            return Err("Fullscreen attach requires a pinned node alias".into());
        };
        let profile = harw_home::active_profile_name(&home);
        let profile_dir =
            crate::session_serve_remote::remote_state_dir_for_profile(&home, &profile)?;
        let pins_path = profile_dir.join(crate::session_listener::PEERS_FILE);
        let pins = read_pins(&pins_path)?;
        let pin = selected_pin(&pins, expected_node)?.to_owned();
        let node = NodeId::try_from_str(expected_node).map_err(|error| error.to_string())?;
        let (peers, _) = crate::session_listener::parse_peers(&pins);
        if !peers.is_known(&node) {
            return Err("The selected host key is absent or invalid".into());
        }
        let custody = NodeCustodyConfig::load(&home, &profile)?;
        let local = load_node_identity(&home, &profile).await?;
        if local.node_id() != &custody.node {
            return Err("Local enrollment changed while establishing the hosted client".into());
        }
        let local_key = local.identity.public_key.clone();
        let verifier: Arc<dyn NodeVerifier> = Arc::new(TranscriptWrappedVerifier::new(peers));
        let dialer = match route {
            NodeRoute::DirectOptIn => Dialer::Direct {
                endpoint: endpoint.clone(),
                local,
                verifier,
            },
            #[cfg(any(
                feature = "onion",
                feature = "eop-client",
                feature = "onion-terminal-client",
                all(unix, feature = "onion-operator-command-client")
            ))]
            NodeRoute::OnionOnly => {
                use harw_session_remote::{OnionClientConfig, OnionConnector};
                let locator = endpoint
                    .parse()
                    .map_err(|_| "Invalid v3 Onion locator".to_owned())?;
                let tor_root = profile_dir.join("attach-tor-client");
                let state = tor_root.join("state");
                let cache = tor_root.join("cache");
                for path in [&tor_root, &state, &cache] {
                    crate::session_serve::private_dir(path)?;
                }
                let connector =
                    OnionConnector::launch(local, verifier, &OnionClientConfig::new(state, cache))
                        .map_err(|error| error.to_string())?;
                Dialer::Onion {
                    locator,
                    connector: Box::new(connector),
                }
            }
            #[cfg(not(any(
                feature = "onion",
                feature = "eop-client",
                feature = "onion-terminal-client",
                all(unix, feature = "onion-operator-command-client")
            )))]
            NodeRoute::OnionOnly => {
                return Err("This build has no Onion client for the selected host".into());
            }
        };
        let alias = alias.clone();
        let source = Self {
            home,
            profile,
            pins_path,
            target,
            alias,
            node,
            pin,
            custody,
            local_key,
            dialer,
        };
        source.verify().map_err(|error| error.to_string())?;
        Ok(source)
    }
}

impl HostedConnector for PinnedSource {
    fn alias(&self) -> &str {
        &self.alias
    }

    fn node(&self) -> &str {
        self.node.as_str()
    }

    fn verify(&self) -> Result<(), PortError> {
        if harw_home::active_profile_name(&self.home) != self.profile {
            return Err(PortError::Revoked);
        }
        let record = alias_store()
            .ok()
            .and_then(|store| store.get(&self.alias).ok().flatten())
            .ok_or(PortError::Revoked)?;
        if target_from_record(&record).ok().as_ref() != Some(&self.target) {
            return Err(PortError::Revoked);
        }
        let pins = read_pins(&self.pins_path).map_err(|_| PortError::Revoked)?;
        if selected_pin(&pins, self.node()).ok() != Some(self.pin.as_str()) {
            return Err(PortError::Revoked);
        }
        let custody =
            NodeCustodyConfig::load(&self.home, &self.profile).map_err(|_| PortError::Revoked)?;
        if !custody.same_custody(&self.custody) {
            return Err(PortError::Revoked);
        }
        Ok(())
    }

    fn connect(&self) -> PortFuture<'_, Arc<dyn SessionPort>> {
        Box::pin(async move {
            self.verify()?;
            let key = self
                .custody
                .public_key(&self.custody.authhub().map_err(|_| PortError::Revoked)?)
                .await
                .map_err(|_| PortError::Revoked)?;
            if key != self.local_key {
                return Err(PortError::Revoked);
            }
            let mut options = ConnectOptions::new("harw attach (fullscreen)");
            options.requested_caps = Some(ClientCaps::ALL);
            options.features = [
                features::HISTORY,
                features::CHILD_FRAMES,
                features::JOB_FRAMES,
                features::MANAGE,
                features::EXACT_TURN_INTERRUPT_V1,
            ]
            .into_iter()
            .map(str::to_owned)
            .collect();
            let cancellation = ConnectCancellation::new();
            let connection = match &self.dialer {
                Dialer::Direct {
                    endpoint,
                    local,
                    verifier,
                } => {
                    let addr = tokio::time::timeout(
                        std::time::Duration::from_secs(8),
                        tokio::net::lookup_host(endpoint),
                    )
                    .await
                    .map_err(|_| PortError::Transport("selected endpoint lookup timed out".into()))?
                    .map_err(|_| PortError::Transport("selected endpoint lookup failed".into()))?
                    .next()
                    .ok_or_else(|| {
                        PortError::Transport("selected endpoint has no address".into())
                    })?;
                    connect_pinned_direct(
                        NodeEndpoint {
                            addr,
                            expected_node: self.node.clone(),
                        },
                        local,
                        verifier.as_ref(),
                        options,
                        &cancellation,
                    )
                    .await
                }
                #[cfg(any(
                    feature = "onion",
                    feature = "eop-client",
                    feature = "onion-terminal-client",
                    all(unix, feature = "onion-operator-command-client")
                ))]
                Dialer::Onion { locator, connector } => {
                    connector
                        .connect_pinned(locator, &self.node, options, &cancellation)
                        .await
                }
            }
            .map_err(connect_failure)?;
            self.verify()?;
            if connection.authenticated_node() != Some(&self.node) {
                return Err(PortError::Revoked);
            }
            Ok(Arc::new(RemotePort::new(connection)) as Arc<dyn SessionPort>)
        })
    }
}

fn connect_failure(error: ConnectFailure) -> PortError {
    if error.is_retryable() {
        PortError::Transport(error.to_string())
    } else {
        PortError::Denied(error.to_string())
    }
}

fn read_pins(path: &Path) -> Result<String, String> {
    crate::session_serve_remote::read_peer_pins(path)
}

fn selected_pin<'a>(pins: &'a str, node: &str) -> Result<&'a str, String> {
    let mut matching = pins
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('|'))
        .filter(|(candidate, _)| candidate.trim() == node)
        .map(|(_, key)| key.trim());
    let pin = matching
        .next()
        .ok_or_else(|| "The selected node has no enrolled peer pin".to_owned())?;
    if matching.next().is_some() {
        return Err("The selected node has more than one enrolled peer pin".into());
    }
    Ok(pin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosted_redial_requires_one_exact_pin_for_the_selected_node() {
        assert_eq!(
            selected_pin("# comment\nother|different\n node | exact ", "node").ok(),
            Some("exact")
        );
        assert!(selected_pin("node|first\nnode|second", "node").is_err());
        assert!(selected_pin("node|same\n node |same", "node").is_err());
        assert!(selected_pin("other|key", "node").is_err());
    }
}
