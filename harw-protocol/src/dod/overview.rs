//! Authenticated one-hop correlation on explicit DoD read visits. An issuer
//! can recognize another enrolled device binding. No read grant, route or
//! authority is inherited from it.

mod summary;
#[cfg(test)]
mod tests;

use super::digest_hex;
use crate::PortError;
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};
pub use summary::OverviewSummary;

pub const MAX_OVERVIEW_PEERS: usize = 7;

fn invalid() -> PortError {
    PortError::Protocol("invalid DoD overview".into())
}

fn hash(domain: &str, values: &[&[u8]]) -> String {
    let mut bytes = domain.as_bytes().to_vec();
    for field in values {
        bytes.extend_from_slice(&(field.len() as u64).to_be_bytes());
        bytes.extend_from_slice(field);
    }
    ContentDigest::of(&bytes).to_string()
}

fn publisher(node: &str, key: &[u8; 32]) -> String {
    hash("harw.dod.overview.publisher/v1", &[node.as_bytes(), key])
}

fn commitment(s: &str) -> bool {
    digest_hex(s) && s.bytes().any(|b| b != b'0')
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverviewScope {
    publisher: String,
    viewer: String,
    membership: String,
    peers: Vec<String>,
}

impl OverviewScope {
    /// Build only at the trusted host or during local administrative setup,
    /// using authenticated server and device pins and a live registry lookup.
    #[must_use]
    pub fn from_membership(
        server: (&str, &[u8; 32]),
        owner: (&str, &str),
        device: (&str, &str, &[u8; 32]),
        revision: u64,
    ) -> Option<Self> {
        let (node, pin) = server;
        let (tenant, user) = owner;
        let (device_id, client, client_pin) = device;
        if revision == 0
            || pin == &[0; 32]
            || client_pin == &[0; 32]
            || [node, tenant, user, device_id, client]
                .iter()
                .any(|value| !super::label(value))
        {
            return None;
        }
        let publisher = publisher(node, pin);
        let viewer = hash(
            "harw.dod.overview.viewer/v1",
            &[tenant.as_bytes(), client.as_bytes(), client_pin],
        );
        let membership = hash(
            "harw.dod.overview.membership/v1",
            &[
                publisher.as_bytes(),
                viewer.as_bytes(),
                user.as_bytes(),
                device_id.as_bytes(),
                &revision.to_be_bytes(),
            ],
        );
        Some(Self {
            publisher,
            viewer,
            membership,
            peers: Vec::new(),
        })
    }

    /// The issuer explicitly names each local membership commitment. The
    /// list is effective only for this exact issuer-side binding.
    pub fn with_peers(mut self, owner: &str, peers: &[String]) -> Result<Self, PortError> {
        if self.reference() != owner || !self.peers.is_empty() || peers.is_empty() {
            return Err(PortError::Revoked);
        }
        self.peers = peers.to_vec();
        self.validate()?;
        Ok(self)
    }

    /// Identity of one configured target. This alone grants no authority.
    #[must_use]
    pub fn reference(&self) -> String {
        hash(
            "harw.dod.overview.reference/v1",
            &[
                self.publisher.as_bytes(),
                self.viewer.as_bytes(),
                self.membership.as_bytes(),
            ],
        )
    }

    /// Match the issuer or target to the actual transport-authenticated key.
    #[must_use]
    pub fn matches_publisher(&self, node: &str, pin: &[u8; 32]) -> bool {
        self.validate().is_ok() && pin != &[0; 32] && self.publisher == publisher(node, pin)
    }

    /// This must be called on the original, live issuer. Never take the
    /// union of two lists or follow a downstream issuer's authorizations.
    #[must_use]
    pub fn admits_peer(&self, other: &Self) -> bool {
        self.validate().is_ok()
            && other.validate().is_ok()
            && self.viewer == other.viewer
            && self.publisher != other.publisher
            && self.peers.contains(&other.reference())
    }

    pub fn validate(&self) -> Result<(), PortError> {
        if ![&self.publisher, &self.viewer, &self.membership]
            .into_iter()
            .all(|s| commitment(s))
            || self.peers.len() > MAX_OVERVIEW_PEERS
            || self.peers.iter().enumerate().any(|(i, id)| {
                !commitment(id) || *id == self.reference() || self.peers[..i].contains(id)
            })
        {
            return Err(invalid());
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "view", rename_all = "snake_case", deny_unknown_fields)]
pub enum OverviewRequest {
    /// Resolve authenticated scope without touching findings or the inbox.
    Bind {},
    Read {
        expected: String,
        assignments_only: bool,
    },
}

impl OverviewRequest {
    pub fn validate(&self) -> Result<(), PortError> {
        if matches!(self, Self::Read{expected,..} if !commitment(expected)) {
            return Err(invalid());
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverviewReply {
    pub scope: OverviewScope,
    pub summary: Option<OverviewSummary>,
}

impl OverviewReply {
    pub fn validate_for(&self, request: &OverviewRequest) -> Result<(), PortError> {
        request.validate()?;
        self.scope.validate()?;
        match (request, &self.summary) {
            (OverviewRequest::Bind {}, None) => Ok(()),
            (
                OverviewRequest::Read {
                    expected,
                    assignments_only,
                },
                Some(summary),
            ) if *expected == self.scope.reference() => summary.validate(*assignments_only),
            _ => Err(invalid()),
        }
    }
}
