//! Version of the Sentinel health export shared by the producer and readers.

/// Version of the V1 health document.
pub const SCHEMA_V1: u32 = 1;

/// Maximum age of a health publication, including delivery to an operator.
pub const MAX_HEALTH_AGE_SECS: u64 = 120;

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
