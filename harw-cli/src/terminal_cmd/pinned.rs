//! Explicitly pinned unmanaged terminal transport.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_node_transport::{TranscriptWrappedVerifier, node_key_fingerprint};
use harw_session_remote::terminal::{TerminalConnection, TerminalSnapshot};
use harw_session_remote::{ConnectCancellation, ConnectionProfile, OnionClientConfig, OnionConnector};

use crate::attach_cmd::{NodeRoute, Target, load_node_identity_for_profile};

use super::entry::{ReceiptIdentity, listed};
use super::open_receipts::{Caller, Record};
use super::{require_pinned_alias, resolve_terminal_alias};

pub(super) struct TerminalTarget {
    profile: ConnectionProfile,
    home: PathBuf,
    local_profile: String,
    pin_directory: PathBuf,
    pins: String,
    connector: OnionConnector,
    caller: Caller,
    route_digest: String,
}

impl TerminalTarget {
    pub(super) async fn new(target: Target, home: PathBuf) -> Result<Self, String> {
        let (alias, endpoint, expected_node) = require_onion(target)?;
        let route_digest = digest(endpoint.as_bytes());
        require_pinned_alias(&home, &alias)?;
        let local_profile = harw_home::active_profile_name(&home);
        let pin_directory =
            crate::session_serve_remote::remote_state_dir_for_profile(&home, &local_profile)?;
        let pins = read_pins(&pin_directory)?;
        let pin = pins
            .lines()
            .map(str::trim)
            .filter_map(|line| line.split_once('|'))
            .find_map(|(node, key)| (node.trim() == expected_node).then(|| key.trim()))
            .ok_or("selected host has no pinned key in the enrolled profile")?;
        let profile = ConnectionProfile::from_json(
            &serde_json::json!({
                "version": 1,
                "label": alias,
                "server_node_id": expected_node,
                "server_public_key_hex": pin,
                "onion": endpoint,
            })
            .to_string(),
        )
        .map_err(|error| error.to_string())?;
        if node_key_fingerprint(profile.public_key()).is_none() {
            return Err("selected host has an invalid pinned key".into());
        }
        let local = load_node_identity_for_profile(&home, &local_profile).await?;
        let caller = terminal_caller(&local_profile, &local);
        let (peers, _) = crate::session_listener::parse_peers(&pins);
        let verifier = Arc::new(TranscriptWrappedVerifier::new(peers));
        let tor_root = pin_directory.join("terminal-tor-client");
        let state = tor_root.join("state");
        let cache = tor_root.join("cache");
        for path in [&tor_root, &state, &cache] {
            crate::session_serve::private_dir(path)?;
        }
        let connector =
            OnionConnector::launch(local, verifier, &OnionClientConfig::new(state, cache))
                .map_err(|error| error.to_string())?;
        Ok(Self {
            profile,
            home,
            local_profile,
            pin_directory,
            pins,
            connector,
            caller,
            route_digest,
        })
    }

    pub(super) fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }

    fn require_same_identity(&self) -> Result<(), String> {
        require_pinned_alias(&self.home, self.profile.label())?;
        if harw_home::active_profile_name(&self.home) != self.local_profile
            || read_pins(&self.pin_directory)? != self.pins
        {
            return Err("enrolled profile or peer pins changed during the terminal operation".into());
        }
        Ok(())
    }

    pub(super) async fn connect(&self) -> Result<TerminalConnection, String> {
        self.require_same_identity()?;
        let connection = Box::pin(self.connector.connect_terminal(&self.profile, &ConnectCancellation::new()))
            .await.map_err(|error| format!("{}: {error}", self.profile.label()))?;
        self.require_same_identity()?;
        Ok(connection)
    }

    pub(super) async fn receipt_identity(&self) -> Result<ReceiptIdentity, String> {
        self.require_same_identity()?;
        let local = load_node_identity_for_profile(&self.home, &self.local_profile).await?;
        let (alias, endpoint, node) = require_onion(resolve_terminal_alias(self.profile.label())?)?;
        if terminal_caller(&self.local_profile, &local) != self.caller
            || alias != self.profile.label() || node != self.profile.node_id().as_str()
            || digest(endpoint.as_bytes()) != self.route_digest
        {
            return Err("The pinned terminal receipt's route or caller changed".into());
        }
        self.require_same_identity()?;
        Ok(ReceiptIdentity { home: self.home.clone(), caller: self.caller.clone(), managed_enrollment: None })
    }

    pub(super) fn route_binding(&self, identity: &ReceiptIdentity, connection: &TerminalConnection) -> Result<String, String> {
        if identity.managed_enrollment.is_some() || connection.authenticated_node() != self.profile.node_id() {
            return Err("The pinned terminal receipt's transport changed".into());
        }
        Ok(self.route_digest.clone())
    }

    pub(super) async fn lookup_saved(
        &self,
        identity: &ReceiptIdentity,
        receipt: &Record,
    ) -> Result<Option<TerminalSnapshot>, String> {
        if identity.managed_enrollment.is_some() || receipt.binding.endpoint != self.route_digest {
            return Err("The saved terminal Open is bound to another pinned route".into());
        }
        let mut connection = self.connect().await?;
        self.route_binding(identity, &connection)?;
        if !receipt.permits_profile(connection.profiles()) {
            return Err("The saved execution profile and account are no longer granted.".into());
        }
        let sessions = listed(&mut connection).await?;
        Ok(sessions.into_iter().find(|row| receipt.matches_snapshot(row)))
    }
}

fn terminal_caller(profile: &str, local: &harw_node_transport::LocalNode) -> Caller {
    Caller { profile: profile.to_owned(), node: local.node_id().as_str().to_owned(), pin: digest(&local.identity.public_key) }
}

fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn read_pins(directory: &Path) -> Result<String, String> {
    crate::session_serve_remote::read_private_peer_pins(directory)
        .map_err(|_| "private enrolled-profile peer pins are unavailable".into())
}

fn require_onion(target: Target) -> Result<(String, String, String), String> {
    let Target::Node {
        alias,
        endpoint,
        expected_node,
        route: NodeRoute::OnionOnly,
    } = target
    else {
        return Err("terminal commands require an explicitly pinned Onion host alias".into());
    };
    Ok((alias, endpoint, expected_node))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_and_unix_targets_cannot_connect_to_terminal() {
        assert!(require_onion(Target::Unix("/tmp/test.sock".into())).is_err());
        assert!(
            require_onion(Target::Node {
                alias: "lab".into(),
                endpoint: "127.0.0.1:8080".into(),
                expected_node: "node".into(),
                route: NodeRoute::DirectOptIn
            })
            .is_err()
        );
    }
}
