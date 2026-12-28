//! Compatibility entry for a compiler-linked WorkDriver model.
use crate::HomeChoice;
use harw_native_model_bridge::work_state::CompiledWorkFactory;
use std::{process::ExitCode, sync::OnceLock};

// Preserve single-entry semantics without registering a callable loader.
static ENTERED: OnceLock<()> = OnceLock::new();

/// The embedded UIA runs normally. A verified artifact authenticates neither
/// the originating live turn nor its association with a later worker lease.
/// Until the host can supply that grant, keep the loader out of process-wide
/// state. Even an external implementation of `TurnOwner` must supply its own
/// factory explicitly.
pub fn run_with_embedded_uia_and_work_model(
    artifact: &'static [u8],
    home: HomeChoice,
    _factory: CompiledWorkFactory,
) -> ExitCode {
    if let Err(error) = crate::embedded_uia::verify_embedded(artifact) {
        eprintln!("harw: {error}");
        return ExitCode::from(2);
    }
    if ENTERED.set(()).is_err() {
        eprintln!("harw: embedded work-model entry already used");
        return ExitCode::from(2);
    }
    crate::run_with_embedded_uia(artifact, home)
}
