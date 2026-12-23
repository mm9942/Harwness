//! Device-bound wake registration. Authenticated scope is selected by the
//! transport. A registration confers no authority to read or answer an event.

use super::digest_hex;
use crate::PortError;
use serde::{Deserialize, Deserializer, Serialize};

/// Upper bound for the complete JSON envelope, including whitespace.
pub const MAX_WAKE_MESSAGE_BYTES: usize = 8 * 1024;
/// Upper bound of one reported lease. A `Register` consent ends there, and its
/// rotations retain the original expiry. The host renews the lease of a
/// `RegisterStanding` consent while the Owner role stands.
pub const MAX_WAKE_TTL_SECS: i64 = 24 * 60 * 60;

/// The bearer is write-only. Keep the entire request out of diagnostics.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WakeRequest {
    #[serde(deserialize_with = "empty_inspect")]
    Inspect,
    /// Inspect as a client that knows standing consents. An older host refuses
    /// this kind without an effect.
    #[serde(deserialize_with = "empty_inspect")]
    InspectStanding,
    Register {
        expected_authority: String,
        expected_revision: u64,
        token: String,
    },
    /// The owner's consent has no end. The host renews the reported expiry
    /// while the Owner role stands.
    RegisterStanding {
        expected_authority: String,
        expected_revision: u64,
        token: String,
    },
    Withdraw {
        expected_authority: String,
        expected_revision: u64,
    },
}

// Serde's internally tagged unit visitor ordinarily ignores extra fields.
// Inspect must reject selectors, tokens and revisions just like the writes.
fn empty_inspect<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Empty {}
    Empty::deserialize(deserializer).map(|_| ())
}

fn invalid() -> PortError {
    PortError::Protocol("invalid DoD wake registration".into())
}

impl WakeRequest {
    pub const MIN_TOKEN_BYTES: usize = 32;
    pub const MAX_TOKEN_BYTES: usize = 4096;

    /// Validate in place, including after opening an encrypted registration.
    #[must_use]
    pub fn valid_token(token: &str) -> bool {
        (Self::MIN_TOKEN_BYTES..=Self::MAX_TOKEN_BYTES).contains(&token.len())
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    }

    #[must_use]
    pub fn is_inspection(&self) -> bool {
        matches!(self, Self::Inspect | Self::InspectStanding)
    }

    /// Whether this request leaves an active registration behind.
    #[must_use]
    pub fn registers(&self) -> bool {
        matches!(self, Self::Register { .. } | Self::RegisterStanding { .. })
    }

    pub fn validate(&self) -> Result<(), PortError> {
        self.expectation().map(|_| ())
    }

    /// Check a proposed write against the inspected slot before sending
    /// its bearer. The host repeats this check under its own commit lock.
    #[must_use]
    pub fn matches_inspection(&self, current: &WakeReply) -> bool {
        let Ok(Some((authority, revision))) = self.expectation() else {
            return false;
        };
        authority == current.authority
            && revision == current.revision
            && current.validate_for(&Self::Inspect).is_ok()
    }

    fn expectation(&self) -> Result<Option<(&str, u64)>, PortError> {
        let (authority, revision) = match self {
            Self::Inspect | Self::InspectStanding => return Ok(None),
            Self::Register {
                expected_authority,
                expected_revision,
                token,
            }
            | Self::RegisterStanding {
                expected_authority,
                expected_revision,
                token,
            } => {
                if !Self::valid_token(token) {
                    return Err(invalid());
                }
                (expected_authority, expected_revision)
            }
            Self::Withdraw {
                expected_authority,
                expected_revision,
            } => (expected_authority, expected_revision),
        };
        if !digest_hex(authority) || *revision == u64::MAX {
            return Err(invalid());
        }
        Ok(Some((authority, *revision)))
    }
}

/// Revision zero is an unused slot. A withdrawn or expired registration
/// retains a nonzero revision so stale requests cannot restore an older token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "WakeReplyFields")]
pub struct WakeReply {
    /// Opaque commitment to the current enrollment and grant. Mutations
    /// echo this value to fence consent, never to select a different scope.
    pub authority: String,
    pub revision: u64,
    pub expires_unix: Option<i64>,
}

/// The strict wire form of a reply.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WakeReplyFields {
    authority: String,
    revision: u64,
    expires_unix: NullableExpiry,
}

/// Null means no active registration. A missing expiry is unknown and refused,
/// which a plain or `transparent` option would read as null.
#[derive(Deserialize)]
struct NullableExpiry(Option<i64>);

impl From<WakeReplyFields> for WakeReply {
    fn from(fields: WakeReplyFields) -> Self {
        Self {
            authority: fields.authority,
            revision: fields.revision,
            expires_unix: fields.expires_unix.0,
        }
    }
}

impl WakeReply {
    pub fn validate_for(&self, query: &WakeRequest) -> Result<(), PortError> {
        self.validate_at(query, jiff::Timestamp::now().as_second())
    }

    /// Validate a mutation against the inspection on this same visit, after
    /// the request bearer has been consumed. An active lease can rotate its
    /// token only within the originally approved lifetime.
    pub fn validate_change_after(
        &self,
        inspected: &Self,
        registering: bool,
    ) -> Result<(), PortError> {
        let now = jiff::Timestamp::now().as_second();
        inspected.validate_at(&WakeRequest::Inspect, now)?;
        self.validate_at(&WakeRequest::Inspect, now)?;
        self.validate_successor(&inspected.authority, inspected.revision, registering)?;
        if registering
            && inspected.expires_unix.is_some()
            && self.expires_unix != inspected.expires_unix
        {
            return Err(invalid());
        }
        Ok(())
    }

    fn validate_successor(
        &self,
        authority: &str,
        revision: u64,
        registering: bool,
    ) -> Result<(), PortError> {
        if authority != self.authority
            || revision.checked_add(1) != Some(self.revision)
            || self.expires_unix.is_some() != registering
        {
            return Err(invalid());
        }
        Ok(())
    }

    fn validate_at(&self, query: &WakeRequest, now: i64) -> Result<(), PortError> {
        let expected = query.expectation()?;
        if !digest_hex(&self.authority) {
            return Err(invalid());
        }
        if let Some(expiry) = self.expires_unix
            && (self.revision == 0
                || expiry <= 0
                || expiry <= now
                || expiry > now.saturating_add(MAX_WAKE_TTL_SECS))
        {
            return Err(invalid());
        }
        if let Some((authority, revision)) = expected {
            self.validate_successor(authority, revision, query.registers())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
