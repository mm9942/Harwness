//! Portable embedded transport requirements. Process configuration and
//! authenticated route handles are owned by the deployment.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

/// Version reported in runner capability negotiation.
pub const TRANSPORT_MANIFEST_VERSION: u16 = 1;

/// Transport composition selected by the operator at build time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransportProfile {
    /// No embedded transport.
    Offline,
    /// Outbound human client transport.
    Client,
    /// Outbound internal agent transport.
    AgentOutbound,
    /// Internal agent transport and its peer listener.
    AgentPeer,
    /// Human client transport and its gateway listener.
    ClientGateway,
    /// Independent client and internal agent planes.
    DualPlane,
    /// Job-scoped encrypted local IPC, without raw network egress.
    LocalBroker,
}

impl TransportProfile {
    /// The supported public profile names, in declaration order.
    pub const ALL: [Self; 7] = [
        Self::Offline,
        Self::Client,
        Self::AgentOutbound,
        Self::AgentPeer,
        Self::ClientGateway,
        Self::DualPlane,
        Self::LocalBroker,
    ];

    /// The exact spelling used in the bundle and operator configuration.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::Client => "client",
            Self::AgentOutbound => "agent-outbound",
            Self::AgentPeer => "agent-peer",
            Self::ClientGateway => "client-gateway",
            Self::DualPlane => "dual-plane",
            Self::LocalBroker => "local-broker",
        }
    }

    /// The Cargo feature of the generated native dependency. Offline
    /// keeps the existing dependency graph.
    #[must_use]
    pub const fn cargo_feature(self) -> Option<&'static str> {
        match self {
            Self::Offline => None,
            Self::Client => Some("eop-client"),
            Self::AgentOutbound => Some("eop-agent-outbound"),
            Self::AgentPeer => Some("eop-agent-peer"),
            Self::ClientGateway => Some("eop-client-gateway"),
            Self::DualPlane => Some("eop-dual-plane"),
            Self::LocalBroker => Some("eop-local-broker"),
        }
    }

    /// True for profiles with embedded Arti.
    #[must_use]
    pub const fn uses_arti(self) -> bool {
        !matches!(self, Self::Offline | Self::LocalBroker)
    }
}

impl fmt::Display for TransportProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A profile that is not recognized by this manifest version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownTransportProfile(String);

impl fmt::Display for UnknownTransportProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown embedded transport profile {:?}", self.0)
    }
}

impl std::error::Error for UnknownTransportProfile {}

impl FromStr for TransportProfile {
    type Err = UnknownTransportProfile;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|profile| profile.as_str() == value)
            .ok_or_else(|| UnknownTransportProfile(value.to_owned()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Schema {
    #[serde(rename = "harwness.embedded-transport/v1")]
    V1,
}

/// Integrity-bound profile requirement. It carries no credentials, live
/// authority, or proof of a publisher's identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransportManifest {
    schema: Schema,
    /// Transport required from the process that runs the artifact.
    pub profile: TransportProfile,
}

impl TransportManifest {
    /// Creates the current manifest version.
    #[must_use]
    pub const fn new(profile: TransportProfile) -> Self {
        Self {
            schema: Schema::V1,
            profile,
        }
    }
}
