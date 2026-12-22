//! Version of the Sentinel health export shared by the producer and readers.

/// Version of the V1 health document.
pub const SCHEMA_V1: u32 = 1;

/// Maximum age of a health publication, including delivery to an operator.
pub const MAX_HEALTH_AGE_SECS: u64 = 120;

/// Evidence for the complete, nonempty inventory of a single local poll.
/// A comparison needs both the operating configuration and a separate
/// approved revision. No field confers authority over the observed sockets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListenerBaseline {
    /// Digest of the sorted local socket identities including duplicates.
    pub observed: crate::ContentDigest,
    /// A requested pin with no verified revision denotes a refusal.
    pub approval_requested: bool,
    /// Exact operator approval document, absent on rejection or opt-out.
    pub revision: Option<crate::ContentDigest>,
    /// True or false for a verified comparison, unknown otherwise.
    pub matches: Option<bool>,
}

impl ListenerBaseline {
    /// Validate the shape only. Consumers must verify source and freshness.
    #[must_use]
    pub fn consistent(self, configured: bool) -> bool {
        self.revision.is_some() == self.matches.is_some()
            && (self.revision.is_none() || (self.approval_requested && configured))
    }
}

/// A producer must freeze the set before the first poll. Reject duplicates,
/// ambiguous display names and partial inventories rather than normalizing
/// arbitrary exported identifiers into trusted expectations.
#[must_use]
pub fn valid_sensor_inventory(ids: &[String]) -> bool {
    !ids.is_empty()
        && ids.len() <= 64
        && ids.iter().all(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        })
        && ids
            .windows(2)
            .all(|pair| matches!(pair, [left, right] if left < right))
}
