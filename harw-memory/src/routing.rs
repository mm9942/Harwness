//! Processing-destination checks for memory already admitted by the runtime.
//!
//! The runtime resolves the source mount, revalidates visibility and authority,
//! and passes verified bindings to this module before handing off any content.
//! A processing decision does not confer storage, recall, or sharing rights.

use harw_types::{ModelId, ProviderId};

use crate::FactScope;

pub mod federation;
pub mod mounted_facts;

/// Residency and kind of the authoritative memory store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryStorageScope {
    /// Existing project or profile-local facts, with unchanged frontmatter.
    LegacyFacts(FactScope),
    PersonalCloud,
    DeviceLocal,
    /// Strictly local, device-bound storage with no processor egress.
    PrivateLocal,
    Shared,
    Ephemeral,
}

/// A resolved source. The IDs are stable runtime bindings, never storage paths
/// or display labels. The owner ID includes its authority namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemorySpaceRef<'a> {
    pub scope: MemoryStorageScope,
    pub owner: &'a str,
    pub space: &'a str,
    pub storage_node: &'a str,
}

/// Exact configured processor route. A different endpoint or custody revision
/// must have a different route binding, even for the same provider and model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteProcessor<'a> {
    pub route: &'a str,
    pub provider: &'a ProviderId,
    pub model: &'a ModelId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessorDestination<'a> {
    /// Inference within the executing node's local runtime boundary.
    InProcess,
    RemoteInference(RemoteProcessor<'a>),
}

/// Conversation processing ceiling, independent of the selected memory source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MemoryProcessingMode {
    #[default]
    LocalOnly,
    PermitAuthorizedRemoteInference,
}

/// A current processor approval supplied by trusted runtime code after checking
/// its caller, purpose, scope, revision, expiry, and revocation.
///
/// The runtime builds this value for the current disclosure. It must not lift
/// request fields, model output, or stored memory into approval authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteProcessingAuthority<'a> {
    source: MemorySpaceRef<'a>,
    execution_node: &'a str,
    processor: RemoteProcessor<'a>,
}

impl<'a> RemoteProcessingAuthority<'a> {
    #[must_use]
    pub const fn from_verified_route(
        source: MemorySpaceRef<'a>,
        execution_node: &'a str,
        processor: RemoteProcessor<'a>,
    ) -> Self {
        Self {
            source,
            execution_node,
            processor,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryProcessingDenial {
    InvalidBinding,
    LocalStorageBoundary,
    LocalProcessingOnly,
    DestinationDenied,
}

/// Checks a single admitted source against the exact inference destination.
/// For mixed-source input, every source must pass before dispatch.
///
/// # Errors
/// Denies invalid bindings, execution outside device-bound storage, remote
/// inference above the local ceiling, or remote inference without an exact
/// current processor approval.
pub fn validate_memory_processing(
    source: MemorySpaceRef<'_>,
    execution_node: &str,
    mode: MemoryProcessingMode,
    destination: ProcessorDestination<'_>,
    authority: Option<&RemoteProcessingAuthority<'_>>,
) -> Result<(), MemoryProcessingDenial> {
    use MemoryProcessingDenial::{
        DestinationDenied, InvalidBinding, LocalProcessingOnly, LocalStorageBoundary,
    };

    if [
        source.owner,
        source.space,
        source.storage_node,
        execution_node,
    ]
    .into_iter()
    .any(|binding| binding.trim().is_empty())
    {
        return Err(InvalidBinding);
    }
    if matches!(
        source.scope,
        MemoryStorageScope::DeviceLocal
            | MemoryStorageScope::PrivateLocal
            | MemoryStorageScope::Ephemeral
    ) && execution_node != source.storage_node
    {
        return Err(LocalStorageBoundary);
    }

    let ProcessorDestination::RemoteInference(processor) = destination else {
        return Ok(());
    };
    if mode == MemoryProcessingMode::LocalOnly || source.scope == MemoryStorageScope::PrivateLocal {
        return Err(LocalProcessingOnly);
    }
    if [
        processor.route,
        processor.provider.as_str(),
        processor.model.as_str(),
    ]
    .into_iter()
    .any(|binding| binding.trim().is_empty())
    {
        return Err(InvalidBinding);
    }

    if authority.is_some_and(|approval| {
        approval.source == source
            && approval.execution_node == execution_node
            && approval.processor == processor
    }) {
        return Ok(());
    }
    Err(DestinationDenied)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEVICE: MemorySpaceRef<'static> = MemorySpaceRef {
        scope: MemoryStorageScope::DeviceLocal,
        owner: "owner-a",
        space: "personal",
        storage_node: "phone-a",
    };
    const ALLOW_REMOTE: MemoryProcessingMode =
        MemoryProcessingMode::PermitAuthorizedRemoteInference;

    #[test]
    fn remote_processing_requires_the_exact_space_and_processor_route() {
        let provider = ProviderId::from("provider-a");
        let model = ModelId::from("model-a");
        let processor = RemoteProcessor {
            route: "processor-a:1",
            provider: &provider,
            model: &model,
        };
        let authority =
            RemoteProcessingAuthority::from_verified_route(DEVICE, DEVICE.storage_node, processor);
        let check = |source, processor, approval| {
            validate_memory_processing(
                source,
                DEVICE.storage_node,
                ALLOW_REMOTE,
                ProcessorDestination::RemoteInference(processor),
                approval,
            )
        };

        assert_eq!(
            check(DEVICE, processor, None),
            Err(MemoryProcessingDenial::DestinationDenied)
        );
        assert_eq!(check(DEVICE, processor, Some(&authority)), Ok(()));
        assert_eq!(
            check(
                MemorySpaceRef {
                    owner: "owner-b",
                    ..DEVICE
                },
                processor,
                Some(&authority),
            ),
            Err(MemoryProcessingDenial::DestinationDenied)
        );
        assert_eq!(
            check(
                DEVICE,
                RemoteProcessor {
                    route: "processor-a:2",
                    ..processor
                },
                Some(&authority),
            ),
            Err(MemoryProcessingDenial::DestinationDenied)
        );
    }

    #[test]
    fn local_storage_and_local_only_processing_enforce_independent_boundaries() {
        let provider = ProviderId::from("provider-a");
        let model = ModelId::from("model-a");
        let processor = RemoteProcessor {
            route: "processor-a:1",
            provider: &provider,
            model: &model,
        };
        let private = MemorySpaceRef {
            scope: MemoryStorageScope::PrivateLocal,
            ..DEVICE
        };

        for (source, mode) in [
            (DEVICE, MemoryProcessingMode::default()),
            (private, ALLOW_REMOTE),
        ] {
            let authority = RemoteProcessingAuthority::from_verified_route(
                source,
                DEVICE.storage_node,
                processor,
            );
            assert_eq!(
                validate_memory_processing(
                    source,
                    DEVICE.storage_node,
                    mode,
                    ProcessorDestination::RemoteInference(processor),
                    Some(&authority),
                ),
                Err(MemoryProcessingDenial::LocalProcessingOnly)
            );
            assert_eq!(
                validate_memory_processing(
                    source,
                    DEVICE.storage_node,
                    mode,
                    ProcessorDestination::InProcess,
                    None,
                ),
                Ok(())
            );
            assert_eq!(
                validate_memory_processing(
                    source,
                    "cloud-runtime",
                    mode,
                    ProcessorDestination::InProcess,
                    None,
                ),
                Err(MemoryProcessingDenial::LocalStorageBoundary)
            );
        }
    }
}
