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
    /// There is no exact binding in this inventory. Only the host can
    /// distinguish an uninstalled provider from an incomplete inventory.
    Unregistered,
    InterfaceMismatch,
}

/// Passive observation of a single compiled edge. The manifest pin covers
/// the full version and implementation, the ABI selects the edge, and the
/// interface pin records the actual registered bytes. The observation
/// carries no callable, instance, runtime availability or execution right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComponentEvidence {
    pack: PackId,
    abi: FeatureAbi,
    interface: ContentDigest,
}

impl ComponentEvidence {
    #[must_use]
    pub fn pack(self) -> PackId {
        self.pack
    }

    #[must_use]
    pub fn abi(self) -> FeatureAbi {
        self.abi
    }

    #[must_use]
    pub fn interface(self) -> ContentDigest {
        self.interface
    }
}

struct Component<S, R> {
    interface: &'static [u8],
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
                    interface,
                    factory,
                });
                Ok(())
            }
        }
    }

    #[cfg(feature = "work-state")]
    pub(crate) fn registered_interface(
        &self,
        pack: PackId,
        abi: FeatureAbi,
    ) -> Result<&'static [u8], RegistryError> {
        self.entries.get(&(pack, abi))
            .map(|component| component.interface)
            .ok_or(RegistryError::Unregistered)
    }

    /// Inspect a pinned component before binding an activation. Does not
    /// probe the OS, consult a host, or read weights. A missing registration
    /// cannot authorize skipping a demanded or optional edge.
    ///
    /// # Errors
    /// Distinguishes a disabled channel, malformed request, unregistered
    /// release and mismatched interface.
    pub fn discover(
        &self,
        pack: PackId,
        abi: FeatureAbi,
        expected_interface: ContentDigest,
    ) -> Result<ComponentEvidence, RegistryError> {
        abi.check_build()?;
        if pack.0.as_bytes() == &[0; 32] || expected_interface.as_bytes() == &[0; 32] {
            return Err(RegistryError::InvalidPin);
        }
        let component = self
            .entries
            .get(&(pack, abi))
            .ok_or(RegistryError::Unregistered)?;
        let interface = ContentDigest::of(component.interface);
        if interface != expected_interface {
            return Err(RegistryError::InterfaceMismatch);
        }
        Ok(ComponentEvidence { pack, abi, interface })
    }

    /// Return the exact linked factory without invoking it. Recheck the
    /// binding in this registry even if a different inventory was observed.
    pub fn resolve(
        &self,
        pack: PackId,
        abi: FeatureAbi,
        expected_interface: ContentDigest,
    ) -> Result<fn(S) -> R, RegistryError> {
        let edge = self.discover(pack, abi, expected_interface)?;
        self.entries
            .get(&(edge.pack(), edge.abi()))
            .map(|component| component.factory)
            .ok_or(RegistryError::Unregistered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_is_passive_and_cannot_supply_a_different_inventory() {
        let mut registry = Registry::<(), ()>::default();
        let pack = PackId(ContentDigest::of(b"manifest@1.2.3"));
        let abi = FeatureAbi::RecallMetadataV1;
        let pin = ContentDigest::of(b"recall/v1");
        registry.register(pack, abi, b"recall/v1", |_| panic!("unexpected load")).unwrap();
        let edge = registry.discover(pack, abi, pin).unwrap();
        assert_eq!((edge.pack(), edge.abi(), edge.interface()), (pack, abi, pin));
        assert!(registry.resolve(pack, abi, pin).is_ok());
        let mut other = Registry::<(), ()>::default();
        assert_eq!(
            other.resolve(edge.pack(), edge.abi(), edge.interface()).err(),
            Some(RegistryError::Unregistered)
        );
        other.register(pack, abi, b"recall/v2", |_| panic!("wrong interface")).unwrap();
        assert_eq!(
            other.resolve(edge.pack(), edge.abi(), edge.interface()).err(),
            Some(RegistryError::InterfaceMismatch)
        );
        let next = PackId(ContentDigest::of(b"manifest@1.2.4"));
        assert_eq!(registry.discover(next, abi, pin), Err(RegistryError::Unregistered));
        let zero = "0".repeat(64).parse::<ContentDigest>().unwrap();
        assert_eq!(registry.discover(PackId(zero), abi, pin), Err(RegistryError::InvalidPin));
        assert_eq!(registry.discover(pack, abi, zero), Err(RegistryError::InvalidPin));
    }

    #[test]
    fn optional_discovery_distinguishes_disabled_from_missing_for_every_channel() {
        let pack = PackId(ContentDigest::of(b"pack"));
        let pin = ContentDigest::of(b"shared bytes");
        let mut registry = Registry::<(), ()>::default();
        for (abi, enabled) in [
            (FeatureAbi::RecallMetadataV1, true),
            (FeatureAbi::SessionContextV1, cfg!(feature = "session-context")),
            (FeatureAbi::WorkStateV1, cfg!(feature = "work-state")),
        ] {
            let missing = if enabled {
                RegistryError::Unregistered
            } else {
                RegistryError::FeatureDisabled
            };
            assert_eq!(registry.discover(pack, abi, pin), Err(missing));
            let registration = registry.register(pack, abi, b"shared bytes", |_| panic!("loaded"));
            if enabled {
                assert_eq!(registration, Ok(()));
                assert_eq!(registry.discover(pack, abi, pin).unwrap().abi(), abi);
            } else {
                assert_eq!(registration, Err(RegistryError::FeatureDisabled));
                assert_eq!(registry.discover(pack, abi, pin), Err(RegistryError::FeatureDisabled));
            }
        }
    }
}
