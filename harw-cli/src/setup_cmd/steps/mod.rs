//! Adapters which reuse one existing local operation each. Every effect is
//! followed by an independent read. None of these steps implies another.

pub(super) mod assistant;
pub(super) mod devices;
pub(super) mod identity;
pub(super) mod memory;
pub(super) mod project;
pub(super) mod service;
pub(super) mod tools;
pub(super) mod web;

use super::{
    flow::{Evidence, PlanArgs, adapter, unchanged},
    journal::Receipt,
    local::{STORAGE, Site},
};

/// Where the assistant and its Onion access can run at all.
const HOSTED: bool = cfg!(all(target_os = "linux", feature = "onion"));
#[cfg(not(all(target_os = "linux", feature = "onion")))]
const UNSUPPORTED: &str =
    "Dieser Schritt benötigt ein lokales Linux-Gateway mit Onion-Unterstützung.";

/// The outcome after one attempt. The local state decides, not the report
/// of the operation. An error keeps the receipt admitted and thus unknown.
pub(super) fn settle(
    site: &Site,
    args: &PlanArgs,
    receipt: &Receipt,
    attempt: Result<(), String>,
) -> Result<Evidence, String> {
    let root = site.require_root()?;
    if let Some(evidence) = adapter(args.goal).reconcile(site, &root, args, receipt)? {
        return Ok(evidence);
    }
    match attempt {
        Err(_) if unchanged(site, args, &receipt.review) => Ok(Evidence::NotApplied),
        Err(error) => Err(error),
        Ok(()) => Err(STORAGE.into()),
    }
}

/// Existing operations may start a runtime of their own, which must not
/// happen on a thread that already drives one.
pub(super) fn off_runtime<T: Send>(
    work: impl FnOnce() -> Result<T, String> + Send,
) -> Result<T, String> {
    std::thread::scope(|scope| scope.spawn(work).join().map_err(|_| STORAGE.to_owned())?)
}
