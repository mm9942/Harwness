//! The only request/response contract on the internal readiness inlet.

use serde::{Deserialize, Serialize};

/// Fixed read-only internal endpoint.
pub const INTERNAL_PROBE_PATH: &str = "/harw/agent-internal/v1/probe";
/// Maximum response size on the wire, independent of upstream HTTP limits.
pub const MAX_INTERNAL_PROBE_RESPONSE: usize = 256;

/// Identifiers reported only after the caller has been authenticated.
/// A decoded reply is not itself a transport or peer proof.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InternalProbeReply {
    pub service: String,
    pub locator_generation: u64,
    pub publication_generation: u64,
}
