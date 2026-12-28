//! Explicit compiler-linked native WorkDriver model composition. No global
//! model, session, lease, or owner state is retained here. The immutable code
//! pointer is installed once by a trusted compiled entrypoint, not by config,
//! a tool, a provider response or an agent.
use crate::HomeChoice;
use harw_native_model_bridge::work_state::CompiledWorkFactory;
use std::{process::ExitCode, sync::OnceLock};

static FACTORY: OnceLock<CompiledWorkFactory> = OnceLock::new();
pub(crate) fn factory() -> Option<CompiledWorkFactory> {
    FACTORY.get().copied()
}

/// Explicit variant of the existing embedded UIA entrypoint. A generated
/// binary can link a verified engine + its private weights and pass the
/// statically compiled factory. All ordinary Harw binaries remain unchanged.
/// The result is a per-claim diagnostic review hint, not an authority or a
/// replacement for the deterministic WorkDriver.
pub fn run_with_embedded_uia_and_work_model(
    artifact: &'static [u8],
    home: HomeChoice,
    factory: CompiledWorkFactory,
) -> ExitCode {
    if let Err(error) = crate::embedded_uia::verify_embedded(artifact) {
        eprintln!("harw: {error}");
        return ExitCode::from(2);
    }
    if FACTORY.set(factory).is_err() {
        eprintln!("harw: compiled work-model factory already installed");
        return ExitCode::from(2);
    }
    crate::run_with_embedded_uia(artifact, home)
}
