//! Validation of the public v1 connection descriptor emitted by enrollment.
//!
//! The descriptor supplies routes and an expected key. Admission still
//! belongs to the caller's trust store and to the remote node.

use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;

use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, node_key_fingerprint};
use harw_onion::OnionLocator;
use harw_types::NodeId;
use serde::{Deserialize, Serialize, Serializer};

const VERSION: u32 = 1;
const MAX_DOCUMENT_BYTES: usize = 16 * 1024;
const MAX_NAME_BYTES: usize = 128;

/// A validated public v1 node profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionProfile {
    label: String,
    node_id: NodeId,
    public_key: Vec<u8>,
    direct: Option<SocketAddr>,
    onion: Option<OnionLocator>,
    admin_url: Option<String>,
    owner_status_hub: Option<OwnerStatusHubProfile>,
}

/// The independent pin and locator used for fenced owner status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerStatusHubProfile {
    node_id: NodeId,
    public_key: Vec<u8>,
    onion: OnionLocator,
}

/// A profile document failed to parse or validate.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ProfileError {
    #[error("profile document is too large")]
    TooLarge,
    #[error("invalid profile JSON at line {line}, column {column}")]
    Json { line: usize, column: usize },
    #[error("invalid profile: {0}")]
    Invalid(&'static str),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProfileV1 {
    version: u32,
    label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    endpoint: String,
    server_node_id: String,
    server_public_key_hex: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    onion: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    admin_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_status_hub: Option<HubV1>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct HubV1 {
    node_id: String,
    public_key_hex: String,
    onion: String,
}

impl ConnectionProfile {
    /// Parses and normalizes a bounded v1 JSON descriptor.
    ///
    /// # Errors
    /// The document is oversized, malformed, or has invalid or conflicting fields.
    pub fn from_json(json: &str) -> Result<Self, ProfileError> {
        if json.len() > MAX_DOCUMENT_BYTES {
            return Err(ProfileError::TooLarge);
        }
        let profile: ProfileV1 =
            serde_json::from_str(json).map_err(|error| ProfileError::Json {
                line: error.line(),
                column: error.column(),
            })?;
        if profile.version != VERSION {
            return Err(ProfileError::Invalid("unsupported version"));
        }
        if profile.label.trim().is_empty()
            || profile.label.len() > MAX_NAME_BYTES
            || profile.label.chars().any(char::is_control)
        {
            return Err(ProfileError::Invalid(
                "label must be nonblank and at most 128 bytes without control characters",
            ));
        }

        let node_id = parse_node_id(&profile.server_node_id)?;
        let public_key = parse_public_key(&profile.server_public_key_hex)?;
        let onion = profile.onion.as_deref().map(parse_onion).transpose()?;
        let direct = if profile.endpoint.is_empty() {
            None
        } else {
            let addr = profile.endpoint.parse().map_err(|_| {
                ProfileError::Invalid("direct endpoint must be an IP address with a port")
            })?;
            if !is_direct_addr(addr) {
                return Err(ProfileError::Invalid(
                    "direct endpoint must be unicast with a nonzero port",
                ));
            }
            Some(addr)
        };
        if direct.is_none() && onion.is_none() {
            return Err(ProfileError::Invalid(
                "profile must publish at least one route",
            ));
        }
        let admin_url = profile
            .admin_url
            .as_deref()
            .map(parse_admin_url)
            .transpose()?;
        let owner_status_hub = profile
            .owner_status_hub
            .map(|hub| {
                let owner_onion = onion.as_ref().ok_or(ProfileError::Invalid(
                    "owner status requires an Onion route for the owner",
                ))?;
                let hub = OwnerStatusHubProfile {
                    node_id: parse_node_id(&hub.node_id)?,
                    public_key: parse_public_key(&hub.public_key_hex)?,
                    onion: parse_onion(&hub.onion)?,
                };
                if node_key_fingerprint(&public_key).is_none()
                    || node_key_fingerprint(&hub.public_key).is_none()
                {
                    return Err(ProfileError::Invalid(
                        "owner status requires two nonzero node keys",
                    ));
                }
                if hub.node_id == node_id
                    || hub.public_key == public_key
                    || hub.onion.host() == owner_onion.host()
                {
                    return Err(ProfileError::Invalid(
                        "owner status requires a distinct hub node, key and Onion service",
                    ));
                }
                Ok(hub)
            })
            .transpose()?;

        Ok(Self {
            label: profile.label,
            node_id,
            public_key,
            direct,
            onion,
            admin_url,
            owner_status_hub,
        })
    }

    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    #[must_use]
    pub fn node_id(&self) -> &NodeId {
        &self.node_id
    }

    #[must_use]
    pub fn public_key(&self) -> &[u8] {
        &self.public_key
    }

    #[must_use]
    pub const fn direct_addr(&self) -> Option<SocketAddr> {
        self.direct
    }

    #[must_use]
    pub fn onion(&self) -> Option<&OnionLocator> {
        self.onion.as_ref()
    }

    #[must_use]
    pub fn admin_url(&self) -> Option<&str> {
        self.admin_url.as_deref()
    }

    #[must_use]
    pub fn owner_status_hub(&self) -> Option<&OwnerStatusHubProfile> {
        self.owner_status_hub.as_ref()
    }
}

impl FromStr for ConnectionProfile {
    type Err = ProfileError;

    fn from_str(json: &str) -> Result<Self, Self::Err> {
        Self::from_json(json)
    }
}

impl Serialize for ConnectionProfile {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ProfileV1 {
            version: VERSION,
            label: self.label.clone(),
            endpoint: self.direct.map(|addr| addr.to_string()).unwrap_or_default(),
            server_node_id: self.node_id.to_string(),
            server_public_key_hex: hex::encode(&self.public_key),
            onion: self.onion.as_ref().map(ToString::to_string),
            admin_url: self.admin_url.clone(),
            owner_status_hub: self.owner_status_hub.as_ref().map(|hub| HubV1 {
                node_id: hub.node_id.to_string(),
                public_key_hex: hex::encode(&hub.public_key),
                onion: hub.onion.to_string(),
            }),
        }
        .serialize(serializer)
    }
}

impl OwnerStatusHubProfile {
    #[must_use]
    pub fn node_id(&self) -> &NodeId {
        &self.node_id
    }

    #[must_use]
    pub fn public_key(&self) -> &[u8] {
        &self.public_key
    }

    #[must_use]
    pub fn onion(&self) -> &OnionLocator {
        &self.onion
    }
}

fn parse_node_id(value: &str) -> Result<NodeId, ProfileError> {
    let bad = ProfileError::Invalid("invalid node ID");
    if value.is_empty()
        || value.len() > MAX_NAME_BYTES
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(bad);
    }
    NodeId::try_from_str(value).map_err(|_| bad)
}

fn parse_public_key(value: &str) -> Result<Vec<u8>, ProfileError> {
    if value.len() != ML_DSA_65_PUBLIC_KEY_LEN * 2 {
        return Err(ProfileError::Invalid("wrong ML-DSA-65 public key length"));
    }
    hex::decode(value).map_err(|_| ProfileError::Invalid("public key must be hexadecimal"))
}

fn parse_onion(value: &str) -> Result<OnionLocator, ProfileError> {
    value
        .parse()
        .map_err(|_| ProfileError::Invalid("invalid v3 Onion locator"))
}

fn is_direct_addr(addr: SocketAddr) -> bool {
    let ip = addr.ip().to_canonical();
    addr.port() != 0
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !matches!(ip, IpAddr::V4(v4) if v4.is_broadcast())
}

/// Matches the mobile v1 admin URL policy and preserves a base path.
fn parse_admin_url(value: &str) -> Result<String, ProfileError> {
    const BAD: ProfileError =
        ProfileError::Invalid("admin URL must be https://host (http only for localhost)");
    let value = value.trim().trim_end_matches('/');
    if value.is_empty()
        || value.len() > 256
        || !value.bytes().all(|b| b.is_ascii_graphic())
        || value.contains(['@', '?', '#', '\\'])
    {
        return Err(BAD);
    }
    let valid = if let Some(rest) = value.strip_prefix("https://") {
        !rest.is_empty() && !rest.starts_with(['/', ':'])
    } else if let Some(rest) = value
        .strip_prefix("http://127.0.0.1")
        .or_else(|| value.strip_prefix("http://localhost"))
    {
        rest.is_empty() || rest.starts_with([':', '/'])
    } else {
        false
    };
    if !valid {
        return Err(BAD);
    }
    Ok(value.to_owned())
}
