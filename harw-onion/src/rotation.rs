//! Pure locator-generation constraints for a future make-before-break owner.
//!
//! These types express shape only. They are NOT authenticated route offers,
//! trusted pins, proof of publication, authorization, a durable generation
//! allocator or a publisher controller. A caller must separately authenticate
//! and persist every transition before using it. No network or filesystem
//! effects occur here.

use std::num::NonZeroU64;

use crate::OnionLocator;

/// Structural errors, deliberately free of addresses and key material.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RotationShapeError {
    /// Generations must start at one.
    #[error("zero locator generation")]
    ZeroGeneration,
    /// The generation allocator has exhausted its namespace.
    #[error("locator generation exhausted")]
    GenerationExhausted,
    /// The proposed generation is not the next locally reserved generation.
    #[error("candidate generation does not match the reservation")]
    UnexpectedGeneration,
    /// The supplied high-water mark predates the active generation.
    #[error("locator high-water predates active generation")]
    InvalidHighWater,
    /// Changing a virtual port is not a new Onion identity.
    #[error("candidate reuses the active Onion identity")]
    SameIdentity,
    /// The candidate or active identity conflicts with another live service.
    #[error("Onion identity conflicts with another service")]
    IdentityConflict,
}

/// Monotone locator generation for one logical service, independent of
/// traffic-key epochs and process incarnations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocatorGeneration(NonZeroU64);

impl LocatorGeneration {
    /// The initial imported/provisioned generation.
    pub const FIRST: Self = Self(NonZeroU64::MIN);

    /// Validate a persisted generation.
    pub fn new(value: u64) -> Result<Self, RotationShapeError> {
        NonZeroU64::new(value)
            .map(Self)
            .ok_or(RotationShapeError::ZeroGeneration)
    }

    /// The persisted numeric value.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }

    /// Compute the next reservation. Persist before using it; a canceled
    /// generation must not be reallocated.
    pub fn next(self) -> Result<Self, RotationShapeError> {
        self.get()
            .checked_add(1)
            .ok_or(RotationShapeError::GenerationExhausted)
            .and_then(Self::new)
    }
}

/// A locator with a logical service's generation. This is data, not a pin
/// or authentication witness. The locator's Debug implementation is redacted.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LocatorVersion {
    generation: LocatorGeneration,
    locator: OnionLocator,
}

impl LocatorVersion {
    /// Construct untrusted locator-version data.
    #[must_use]
    pub fn new(generation: LocatorGeneration, locator: OnionLocator) -> Self {
        Self {
            generation,
            locator,
        }
    }

    /// The logical service's locator generation.
    #[must_use]
    pub const fn generation(&self) -> LocatorGeneration {
        self.generation
    }

    /// The validated locator syntax, not a verified remote identity.
    #[must_use]
    pub fn locator(&self) -> &OnionLocator {
        &self.locator
    }
}

/// Check the shape of one new local reservation against the active record
/// and other live service locators. Host equality deliberately ignores the
/// virtual port. `issued_high_water` is the durable value *before* reserving
/// the candidate; it may be ahead of active after an aborted rotation.
///
/// This does not validate retired history, a signature, a peer, generation
/// lineage, path isolation, a service lease or any publication/readiness.
/// Remote catch-up needs a separately authenticated continuity chain, not
/// this local allocation check.
pub fn validate_rotation_candidate(
    active: &LocatorVersion,
    issued_high_water: LocatorGeneration,
    candidate: &LocatorVersion,
    other_live: &[OnionLocator],
) -> Result<(), RotationShapeError> {
    if issued_high_water < active.generation() {
        return Err(RotationShapeError::InvalidHighWater);
    }
    if candidate.generation() != issued_high_water.next()? {
        return Err(RotationShapeError::UnexpectedGeneration);
    }
    if candidate.locator().host() == active.locator().host() {
        return Err(RotationShapeError::SameIdentity);
    }
    if other_live.iter().any(|other| {
        other.host() == active.locator().host() || other.host() == candidate.locator().host()
    }) {
        return Err(RotationShapeError::IdentityConflict);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const A: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
    const B: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";
    const C: &str = "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:443";

    fn record(
        generation: u64,
        locator: &str,
    ) -> Result<LocatorVersion, Box<dyn std::error::Error>> {
        Ok(LocatorVersion::new(
            LocatorGeneration::new(generation)?,
            locator.parse()?,
        ))
    }

    #[test]
    fn generation_is_nonzero_and_checked() -> TestResult {
        assert_eq!(
            LocatorGeneration::new(0),
            Err(RotationShapeError::ZeroGeneration)
        );
        assert_eq!(LocatorGeneration::FIRST.get(), 1);
        assert_eq!(LocatorGeneration::FIRST.next()?.get(), 2);
        assert_eq!(
            LocatorGeneration::new(u64::MAX)?.next(),
            Err(RotationShapeError::GenerationExhausted)
        );
        Ok(())
    }

    #[test]
    fn fresh_candidate_is_independent_of_other_plane() -> TestResult {
        let active = record(1, A)?;
        let candidate = record(2, C)?;
        let other: OnionLocator = B.parse()?;
        validate_rotation_candidate(&active, active.generation(), &candidate, &[other])?;
        assert!(!format!("{candidate:?}").contains(C));
        Ok(())
    }

    #[test]
    fn port_change_is_not_identity_rotation() -> TestResult {
        let active = record(1, A)?;
        let candidate = LocatorVersion::new(
            LocatorGeneration::new(2)?,
            OnionLocator::new(active.locator().host(), 8443)?,
        );
        assert_eq!(
            validate_rotation_candidate(&active, active.generation(), &candidate, &[]),
            Err(RotationShapeError::SameIdentity)
        );
        Ok(())
    }

    #[test]
    fn other_service_host_is_reserved_even_on_another_port() -> TestResult {
        let active = record(1, A)?;
        let candidate = record(2, B)?;
        let other = OnionLocator::new(candidate.locator().host(), 8443)?;
        assert_eq!(
            validate_rotation_candidate(&active, active.generation(), &candidate, &[other]),
            Err(RotationShapeError::IdentityConflict)
        );
        Ok(())
    }

    #[test]
    fn aborted_generation_cannot_be_reused() -> TestResult {
        let active = record(1, A)?;
        let high_water = LocatorGeneration::new(2)?;
        assert_eq!(
            validate_rotation_candidate(&active, high_water, &record(2, C)?, &[]),
            Err(RotationShapeError::UnexpectedGeneration)
        );
        validate_rotation_candidate(&active, high_water, &record(3, C)?, &[])?;
        assert_eq!(
            validate_rotation_candidate(&active, high_water, &record(4, C)?, &[]),
            Err(RotationShapeError::UnexpectedGeneration)
        );
        Ok(())
    }

    #[test]
    fn active_generation_cannot_be_rolled_back() -> TestResult {
        let active = record(3, C)?;
        assert_eq!(
            validate_rotation_candidate(&active, LocatorGeneration::FIRST, &record(2, A)?, &[]),
            Err(RotationShapeError::InvalidHighWater)
        );
        Ok(())
    }
}
