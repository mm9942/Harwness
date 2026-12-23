//! Selective inference reads from an already mounted legacy fact store.

use std::fmt;

use crate::{FactStore, MemoryError};

use super::{
    MemoryProcessingDenial, MemoryProcessingMode, MemorySpaceRef, MemoryStorageScope,
    ProcessorDestination, RemoteProcessingAuthority, validate_memory_processing,
};

/// One concrete store supplied by the trusted mount resolver.
pub struct MountedFactSource<'store> {
    source: MemorySpaceRef<'store>,
    store: &'store FactStore,
}

/// The pinned route and byte ceiling for a single record lookup. The ceiling
/// covers the on-disk record including metadata, before parsing or projection.
pub struct FactProcessingRequest<'turn> {
    pub execution_node: &'turn str,
    pub mode: MemoryProcessingMode,
    pub destination: ProcessorDestination<'turn>,
    pub max_fact_bytes: usize,
}

/// A fresh read grant for the exact source and name presented to the verifier.
/// A separate processor grant is required when the destination is remote.
pub struct CurrentFactAccess<'turn> {
    pub processor: Option<RemoteProcessingAuthority<'turn>>,
}

/// Text to consider for inference. Legacy record metadata stays with the store.
pub struct FactProcessingText {
    pub description: String,
    pub body: String,
}

#[derive(Debug)]
pub enum MountedFactError {
    ScopeMismatch,
    ReadDenied,
    ProcessingDenied(MemoryProcessingDenial),
    Store(MemoryError),
}

impl fmt::Display for MountedFactError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ScopeMismatch => formatter.write_str("fact store scope does not match mount"),
            Self::ReadDenied => formatter.write_str("fact read denied"),
            Self::ProcessingDenied(reason) => {
                write!(formatter, "fact processing denied: {reason:?}")
            }
            Self::Store(error) => fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for MountedFactError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            _ => None,
        }
    }
}

impl<'store> MountedFactSource<'store> {
    /// Binds the exact resolved source to the opened store. Only the trusted
    /// resolver can establish the relation between the storage root and the
    /// source ID. This check also enforces the store's configured legacy scope.
    ///
    /// # Errors
    /// Returns `ScopeMismatch` for a different scope or a non-legacy space.
    pub fn from_verified_mount(
        source: MemorySpaceRef<'store>,
        store: &'store FactStore,
    ) -> Result<Self, MountedFactError> {
        if source.scope != MemoryStorageScope::LegacyFacts(store.scope()) {
            return Err(MountedFactError::ScopeMismatch);
        }
        Ok(Self { source, store })
    }

    /// Gets one selected record after checking the read grant and processor
    /// destination. The verifier checks the current admitted caller, exact
    /// mount and record selector, and processor authority on every invocation.
    /// Both checks run again before returning the result. Callers with a later
    /// async handoff must revalidate at the actual dispatch boundary.
    ///
    /// # Errors
    /// Denies absent or revoked grants and incompatible destinations.
    /// Propagates bounded-read errors only after authorization is rechecked.
    pub fn read_for_processing<'turn>(
        &self,
        name: &str,
        request: FactProcessingRequest<'turn>,
        mut current_access: impl FnMut(MemorySpaceRef<'store>, &str) -> Option<CurrentFactAccess<'turn>>,
    ) -> Result<Option<FactProcessingText>, MountedFactError> {
        let mut revalidate = || {
            let access = current_access(self.source, name).ok_or(MountedFactError::ReadDenied)?;
            validate_memory_processing(
                self.source,
                request.execution_node,
                request.mode,
                request.destination,
                access.processor.as_ref(),
            )
            .map_err(MountedFactError::ProcessingDenied)
        };
        revalidate()?;
        let fact = self.store.read_mounted(name, request.max_fact_bytes);
        revalidate()?;
        let fact = fact.map_err(MountedFactError::Store)?;
        Ok(fact.map(|fact| FactProcessingText {
            description: fact.description,
            body: fact.body,
        }))
    }
}

#[cfg(test)]
mod tests {
    use harw_types::{ModelId, ProviderId};
    use time::OffsetDateTime;

    use super::*;
    use crate::routing::RemoteProcessor;
    use crate::test_support::{TestError, TestResult, ctx};
    use crate::{Fact, FactScope, FactType};

    const SOURCE: MemorySpaceRef<'static> = MemorySpaceRef {
        scope: MemoryStorageScope::LegacyFacts(FactScope::Project),
        owner: "owner-a",
        space: "project-a",
        storage_node: "node-a",
    };

    #[test]
    fn denied_remote_route_precedes_normal_store_errors() -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("temporary store"))?;
        let store =
            FactStore::open(directory.path(), FactScope::Project).map_err(ctx("open store"))?;
        let mounted =
            MountedFactSource::from_verified_mount(SOURCE, &store).map_err(ctx("mount"))?;
        let provider = ProviderId::from("provider-a");
        let model = ModelId::from("model-a");
        let processor = RemoteProcessor {
            route: "route-a",
            provider: &provider,
            model: &model,
        };
        let request = FactProcessingRequest {
            execution_node: SOURCE.storage_node,
            mode: MemoryProcessingMode::PermitAuthorizedRemoteInference,
            destination: ProcessorDestination::RemoteInference(processor),
            max_fact_bytes: 4096,
        };
        let result = mounted.read_for_processing("invalid/name", request, |_, _| {
            Some(CurrentFactAccess { processor: None })
        });
        assert!(matches!(
            result,
            Err(MountedFactError::ProcessingDenied(
                MemoryProcessingDenial::DestinationDenied
            ))
        ));
        Ok(())
    }

    #[test]
    fn reads_only_the_selected_fact_and_revalidates_before_returning_text() -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("temporary store"))?;
        let store =
            FactStore::open(directory.path(), FactScope::Project).map_err(ctx("open store"))?;
        store
            .write(&Fact {
                name: "allowed-note".to_owned(),
                description: "approved description".to_owned(),
                fact_type: FactType::Fact,
                scope: FactScope::Project,
                created: OffsetDateTime::UNIX_EPOCH,
                updated: OffsetDateTime::UNIX_EPOCH,
                confidence: 1.0,
                sources: vec!["file:/internal-source".to_owned()],
                tags: vec!["internal-tag".to_owned()],
                body: "approved evidence".to_owned(),
            })
            .map_err(ctx("write fact"))?;
        let mounted =
            MountedFactSource::from_verified_mount(SOURCE, &store).map_err(ctx("mount"))?;
        let local = |max_fact_bytes| FactProcessingRequest {
            execution_node: SOURCE.storage_node,
            mode: MemoryProcessingMode::default(),
            destination: ProcessorDestination::InProcess,
            max_fact_bytes,
        };
        let selected = |source, name: &str| {
            (source == SOURCE && name == "allowed-note")
                .then_some(CurrentFactAccess { processor: None })
        };
        assert!(matches!(
            mounted.read_for_processing("other-note", local(4096), selected),
            Err(MountedFactError::ReadDenied)
        ));
        assert!(matches!(
            mounted.read_for_processing("allowed-note", local(1), selected),
            Err(MountedFactError::Store(MemoryError::LimitExceeded { .. }))
        ));
        let mut checks = 0;
        let revoked = mounted.read_for_processing("allowed-note", local(4096), |source, name| {
            checks += 1;
            if checks == 1 {
                selected(source, name)
            } else {
                None
            }
        });
        assert!(matches!(revoked, Err(MountedFactError::ReadDenied)));
        assert_eq!(checks, 2);

        let text = mounted
            .read_for_processing("allowed-note", local(4096), selected)
            .map_err(ctx("read fact"))?
            .ok_or(TestError::Missing("fact"))?;
        assert_eq!(text.description, "approved description");
        assert_eq!(text.body.trim(), "approved evidence");

        #[cfg(unix)]
        {
            // The very same one-byte limit above must now fail before reading.
            let path = store.path_for("allowed-note").map_err(ctx("fact path"))?;
            std::fs::hard_link(path, directory.path().join("another-view.md"))
                .map_err(ctx("shared fact"))?;
            assert!(matches!(
                mounted.read_for_processing("allowed-note", local(1), selected),
                Err(MountedFactError::Store(MemoryError::Io { source, .. }))
                    if source.kind() == std::io::ErrorKind::PermissionDenied
            ));
        }
        Ok(())
    }
}
