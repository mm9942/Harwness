//! Compile-only public API probe. The CLI library has doctests disabled.
//! The negative variant is never a Cargo feature/default build target.
#![allow(unexpected_cfgs)]

#[cfg(not(feature = "native-work-advice"))]
compile_error!("requires the native-work-advice feature");
#[cfg(all(harw_raw_claim_probe, harw_issued_claim_probe))]
compile_error!("select exactly one claim probe mode");

use harw_cli::native_work_claim::turn::HostedTurnOwner;

#[cfg(harw_raw_claim_probe)]
type SuppliedClaim = harw_job_runtime::JobClaim;
#[cfg(not(harw_raw_claim_probe))]
type SuppliedClaim = harw_session_store::job_store::IssuedWorkerClaim;

// No execution or fixture claim. The only difference between the two
// compiler invocations is the type of the final argument.
#[allow(dead_code)]
fn check<'a>(
    driver: &'a harw_session_driver::CoreTurnDriver,
    session: &'a harw_core::session::AgentSession,
    handle: &'a harw_core::session::TurnHandle,
    jobs: &'a harw_session_store::JobStore,
    claim: &'a SuppliedClaim,
) -> Option<HostedTurnOwner<'a>> {
    HostedTurnOwner::from_claim(driver, session, handle, jobs, claim) // HARW_CLAIM_PROBE_CALL
}

fn main() {}
