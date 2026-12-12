use std::fmt;
use std::net::SocketAddr;
use std::str::FromStr;

use harw_session_remote as remote;

/// A validated v1 public connection profile.
///
/// Import describes an expected peer key and the available routes. The caller
/// must explicitly trust the key, and the receiving host grants caller access.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionProfile(pub(crate) remote::ConnectionProfile);

impl ConnectionProfile {
    /// Parses and validates a bounded v1 JSON descriptor.
    ///
    /// # Errors
    /// The descriptor is oversized, malformed or contains invalid fields.
    pub fn from_json(json: &str) -> Result<Self, ProfileError> {
        remote::ConnectionProfile::from_json(json)
            .map(Self)
            .map_err(ProfileError::from_remote)
    }

    /// Exports the validated descriptor as canonical v1 JSON.
    ///
    /// # Errors
    /// The descriptor could not be serialized.
    pub fn to_json(&self) -> Result<String, ProfileError> {
        serde_json::to_string(&self.0).map_err(|_| ProfileError::Export)
    }

    /// Display name supplied by the profile.
    #[must_use]
    pub fn label(&self) -> &str {
        self.0.label()
    }

    /// Expected server node ID.
    #[must_use]
    pub fn node_id(&self) -> &str {
        self.0.node_id().as_str()
    }

    /// Expected raw ML-DSA-65 server public key.
    #[must_use]
    pub fn public_key(&self) -> &[u8] {
        self.0.public_key()
    }

    /// Direct IP address, if published.
    #[must_use]
    pub const fn direct_addr(&self) -> Option<SocketAddr> {
        self.0.direct_addr()
    }

    /// Canonical v3 Onion address, including its virtual port, if published.
    #[must_use]
    pub fn onion_address(&self) -> Option<String> {
        self.0.onion().map(ToString::to_string)
    }

    /// Admin base URL, if published.
    #[must_use]
    pub fn admin_url(&self) -> Option<&str> {
        self.0.admin_url()
    }

    /// Independently pinned owner-status hub, if published.
    #[must_use]
    pub fn owner_status_hub(&self) -> Option<OwnerStatusHubProfile<'_>> {
        self.0.owner_status_hub().map(OwnerStatusHubProfile)
    }
}

impl FromStr for ConnectionProfile {
    type Err = ProfileError;

    fn from_str(json: &str) -> Result<Self, Self::Err> {
        Self::from_json(json)
    }
}

impl From<remote::ConnectionProfile> for ConnectionProfile {
    fn from(profile: remote::ConnectionProfile) -> Self {
        Self(profile)
    }
}

/// The owner-status hub descriptor from a v1 public profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnerStatusHubProfile<'a>(&'a remote::OwnerStatusHubProfile);

impl OwnerStatusHubProfile<'_> {
    /// Expected status hub node ID.
    #[must_use]
    pub fn node_id(&self) -> &str {
        self.0.node_id().as_str()
    }

    /// Expected raw ML-DSA-65 status hub public key.
    #[must_use]
    pub fn public_key(&self) -> &[u8] {
        self.0.public_key()
    }

    /// Canonical v3 Onion address, including its virtual port.
    #[must_use]
    pub fn onion_address(&self) -> String {
        self.0.onion().to_string()
    }
}

/// A public connection profile could not be imported or exported.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProfileError {
    /// The descriptor exceeded the 16 KiB limit.
    TooLarge,
    /// The input did not decode as a v1 profile document.
    Json {
        /// Line at which decoding failed.
        line: usize,
        /// Column at which decoding failed.
        column: usize,
    },
    /// A decoded field was invalid, or the document's version was unsupported.
    Invalid {
        /// Validation reason without input values.
        reason: &'static str,
    },
    /// The SDK could not serialize a validated profile.
    Export,
}

impl ProfileError {
    fn from_remote(error: remote::ProfileError) -> Self {
        match error {
            remote::ProfileError::TooLarge => Self::TooLarge,
            remote::ProfileError::Json { line, column } => Self::Json { line, column },
            remote::ProfileError::Invalid(reason) => Self::Invalid { reason },
            _ => Self::Invalid {
                reason: "profile validation failed",
            },
        }
    }
}

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => f.write_str("profile document is too large"),
            Self::Json { line, column } => {
                write!(f, "invalid profile JSON at line {line}, column {column}")
            }
            Self::Invalid { reason } => write!(f, "invalid profile: {reason}"),
            Self::Export => f.write_str("could not serialize the profile"),
        }
    }
}

impl std::error::Error for ProfileError {}
