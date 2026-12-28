//! Host-owned inventory of statically linked advisory factories.
//!
//! Register components from a verified link at composition time. Use the
//! canonical manifest digest as the pack ID: it already covers the product,
//! full version, target, component implementations and optional weights.
//! Pass the original digest bytes through unchanged. The interface digest
//! covers a different input, namely the exact bytes of one typed interface.
//!
//! Resolution is a build availability check. The host still supplies live
//! admission and checks the package when starting each instance.

use harw_digest::ContentDigest;
use std::collections::{BTreeMap, btree_map::Entry};

/// The exact release selected by the host. Never resolve a moving alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PackId(pub ContentDigest);

/// Versions of the typed observation channels provided by this bridge.
/// All variants remain queryable even in builds with optional features off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FeatureAbi {
    WorkStateV1,
    RecallMetadataV1,
    SessionContextV1,
}

impl FeatureAbi {
    fn check_build(self) -> Result<(), RegistryError> {
        let available = match self {
            Self::WorkStateV1 => cfg!(feature = "work-state"),
            Self::RecallMetadataV1 => true,
            Self::SessionContextV1 => cfg!(feature = "session-context"),
        };
        available.then_some(()).ok_or(RegistryError::FeatureDisabled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryError {
    FeatureDisabled,
    InvalidPin,
    Duplicate,
    Unregistered,
    InterfaceMismatch,
}

struct Component<S, R> {
    interface: ContentDigest,
    factory: fn(S) -> R,
}

/// One local registry per factory signature. Bare function pointers match
/// the compiler's linked components and cannot capture a running session.
pub struct Registry<S, R> {
    entries: BTreeMap<(PackId, FeatureAbi), Component<S, R>>,
}

impl<S, R> Default for Registry<S, R> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }
}

impl<S, R> Registry<S, R> {
    /// Bind the trusted compiled entry exactly once for this pack and ABI.
    /// A duplicate registration preserves the original binding.
    pub fn register(
        &mut self,
        pack: PackId,
        abi: FeatureAbi,
        interface: &'static [u8],
        factory: fn(S) -> R,
    ) -> Result<(), RegistryError> {
        abi.check_build()?;
        if pack.0.as_bytes() == &[0; 32] || interface.is_empty() {
            return Err(RegistryError::InvalidPin);
        }
        match self.entries.entry((pack, abi)) {
            Entry::Occupied(_) => Err(RegistryError::Duplicate),
            Entry::Vacant(slot) => {
                slot.insert(Component {
                    interface: ContentDigest::of(interface),
                    factory,
                });
                Ok(())
            }
        }
    }

    /// Return the exact linked factory without invoking it. The caller
    /// supplies the interface pin expected by its typed adapter.
    pub fn resolve(
        &self,
        pack: PackId,
        abi: FeatureAbi,
        expected_interface: ContentDigest,
    ) -> Result<fn(S) -> R, RegistryError> {
        abi.check_build()?;
        let component = self
            .entries
            .get(&(pack, abi))
            .ok_or(RegistryError::Unregistered)?;
        if component.interface != expected_interface {
            return Err(RegistryError::InterfaceMismatch);
        }
        Ok(component.factory)
    }
}
