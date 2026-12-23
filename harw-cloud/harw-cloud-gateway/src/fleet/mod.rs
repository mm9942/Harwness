//! Cooperative hub authority. Role eligibility narrows existing transport and
//! device enrollment policy. The journal stores coordination metadata.

mod machine;
mod store;

pub use machine::*;
pub use store::{HubStore, PrivateJournal, WorkerStore};

#[cfg(feature = "hub-fleet-client")]
mod transport;
#[cfg(feature = "hub-fleet-client")]
pub use transport::FleetDialer;

#[cfg(feature = "hub-fleet-onion")]
mod onion;
#[cfg(feature = "hub-fleet-onion")]
mod runtime;
#[cfg(feature = "hub-fleet-role-keys")]
mod surrender;
#[cfg(feature = "hub-fleet-client")]
pub mod wire;

#[cfg(feature = "hub-fleet-onion")]
pub use onion::{
    FleetTrust, serve_fleet_onion, start_hosted_worker_control,
    start_hosted_worker_control_with_gate,
};
#[cfg(feature = "hub-fleet-protected-service")]
pub use onion::{
    ProtectedFleetHub, ProtectedFleetIngressPins, ProtectedFleetOwnerClient,
    ProtectedFleetOwnerConfig, launch_fleet_onion_protected, launch_fleet_onion_protected_owned,
};
#[cfg(feature = "hub-fleet-onion")]
pub use runtime::FleetRuntime;
#[cfg(feature = "hub-fleet-compile")]
pub use runtime::compile_runtime::{
    CompileAdmission, CompileConfirmation, CompileCurrent, CompileFuture, CompileLookup,
    FleetCompileOwner,
};

#[cfg(feature = "hub-fleet-role-keys")]
pub use surrender::{
    SURRENDER_KEY_NAMESPACE, SurrenderSignFuture, SurrenderSigner, SurrenderTranscript,
    SurrenderVerifier,
};
