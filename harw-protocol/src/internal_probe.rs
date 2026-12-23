//! Readiness and optional, independently negotiated Internal operations.

use std::num::NonZeroU64;

use harw_types::{ContentDigest, NodeId};
use serde::{Deserialize, Serialize};

pub mod memory;
pub mod peer_work;
pub mod runtime;

/// References compared with independent locally configured Internal pins.
/// The wire shape carries neither a public key nor a routable locator.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InternalEndpoint {
    pub node: NodeId,
    pub key_fingerprint: ContentDigest,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InternalDestination {
    pub identity: InternalEndpoint,
    pub service: String,
    pub locator_generation: NonZeroU64,
    pub locator_digest: ContentDigest,
}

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
