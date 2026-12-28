use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

/// A nonzero namespace incarnation; the manager issues it when a logical
/// namespace is created/replaced. Not a job attempt lease or a grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NamespaceGeneration(NonZeroU64);
impl NamespaceGeneration {
    pub const INITIAL: Self = Self(NonZeroU64::MIN);
    #[must_use]
    pub const fn new(value: u64) -> Option<Self> {
        match NonZeroU64::new(value) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }
    /// Exhaustion fails closed, never wraps to a previous incarnation.
    #[must_use]
    pub fn next(self) -> Option<Self> {
        self.get().checked_add(1).and_then(Self::new)
    }
}
