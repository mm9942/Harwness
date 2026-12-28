//! Bounded logical runtime namespaces. These values are addresses, not grants,
//! OS namespace handles, or proof of isolation. The authority adapter must
//! associate an admitted scope and a current generation with each address.

mod generation;
mod path;
mod scope;

pub use generation::NamespaceGeneration;
pub use path::{
    MAX_NAMESPACE_DEPTH, MAX_NAMESPACE_SEGMENT_BYTES, NamespaceError, NamespacePath,
    NamespaceSegment,
};
pub use scope::RuntimeNamespace;

#[cfg(test)]
mod tests;
