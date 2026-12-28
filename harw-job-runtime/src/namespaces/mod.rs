//! Owned, bounded logical namespace registry. This layer tracks exact scope,
//! ancestry and generation. It deliberately neither grants authority nor
//! creates Linux namespaces or cgroups: the caller's admission policy and
//! platform executor own those actions.
//!
//! Retired rows stay as bounded tombstones. Reusing the same address allocates
//! a strictly newer generation. There is no eviction that could resurrect an
//! old handle. Durable recovery still needs an external persisted generation
//! store; this registry has process-local lifetime only.

mod registry;

pub use registry::{NamespaceRegistry, NamespaceRegistryError};

#[cfg(test)]
mod tests;
