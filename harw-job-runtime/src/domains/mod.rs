//! Dedicated host-owned Tokio execution domains.
//!
//! A domain is an in-process scheduling boundary, not a Linux namespace,
//! sandbox, authority grant, or resource guarantee. The host must authorize
//! work and maintain durable job leases before admitting it to a domain.
mod owner;
#[cfg(test)]
mod tests;

pub use owner::{DomainError, DomainHandle, MAX_BLOCKING_THREADS, MAX_IN_FLIGHT, RuntimeDomain};
