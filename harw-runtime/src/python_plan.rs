//! Explicit admission hook for an isolated, already narrowed session builder.
//! Never attach a session-bound source to a shared root or child registry.
mod resolver;
pub use resolver::{PlanAttachment, PlanMandate, PlanOwner};
pub(crate) use resolver::SessionResolver;

use std::sync::Arc;
use harw_agent_dsl::ExecutableAgentIr;
use harw_authority::SandboxSpec;
use harw_extension_api::ExtensionRegistryBuilder;
use harw_tool_python::planning::{NAME, PlanProvider, PlanResolver};
use harw_types::SessionId;

#[derive(Debug, PartialEq, Eq)]
pub enum MountError {
    Contradiction,
    RequiredUnavailable,
    InvalidBinding,
}

/// Only the owner can supply a resolver. None means deliberately unmounted.
/// Run before session start, on the clamped executable and effective sandbox.
/// The caller must also check final activation and collisions after registry build.
pub(crate) fn mount(
    registry: ExtensionRegistryBuilder,
    ir: &ExecutableAgentIr,
    session: &SessionId,
    sandbox: &SandboxSpec,
    resolver: Option<Arc<dyn PlanResolver>>,
) -> Result<(ExtensionRegistryBuilder, Option<Arc<PlanProvider>>), MountError> {
    let surface = ir.tool_surface();
    let admitted = surface.admitted().iter().any(|name| name == NAME);
    let forbidden = surface.forbidden().iter().any(|name| name == NAME);
    let required = ir.selection().is_some_and(|s| s.requires.iter().any(|name| name == NAME));
    match decide(admitted, forbidden, required, resolver.is_some())? {
        false => Ok((registry, None)),
        true => {
            let owner = resolver.ok_or(MountError::RequiredUnavailable)?;
            let provider = PlanProvider::mount(owner, session, sandbox, &ir.snapshot_id().to_string())
                .map_err(|_| MountError::InvalidBinding)?;
            let provider = Arc::new(provider);
            Ok((registry.tool_provider(provider.clone()), Some(provider)))
        }
    }
}

fn decide(admitted: bool, forbidden: bool, required: bool, present: bool) -> Result<bool, MountError> {
    if forbidden && (admitted || required) || present && (!admitted || forbidden) {
        return Err(MountError::Contradiction);
    }
    if required && (!admitted || !present) {
        return Err(MountError::RequiredUnavailable);
    }
    Ok(admitted && present)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_implicit_grant_for_optional_required_or_pass_through() {
        assert_eq!(decide(true, false, false, false), Ok(false));
        assert_eq!(decide(true, false, true, true), Ok(true));
        assert_eq!(decide(false, true, false, false), Ok(false));
        assert_eq!(decide(false, false, true, true), Err(MountError::Contradiction));
        assert_eq!(decide(true, false, true, false), Err(MountError::RequiredUnavailable));
        assert_eq!(decide(false, false, true, false), Err(MountError::RequiredUnavailable));
        assert_eq!(decide(false, true, false, true), Err(MountError::Contradiction));
        assert_eq!(decide(true, true, false, false), Err(MountError::Contradiction));
    }
}
