//! Selective inference reads from an already mounted legacy fact store.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::{FactStore, MemoryError};

mod local_features;
mod dream_feedback_features;
pub use dream_feedback_features::{DreamFeedbackFeatures,DreamFeedbackObservation,DreamFeedbackRefusal,DREAM_FEEDBACK_MAX_ROWS};
pub use local_features::{LocalMemoryFactSelection,LocalMemoryFactObservation,LocalMemoryFeatureInput};

use super::{
    MemoryProcessingDenial, MemoryProcessingMode, MemorySpaceRef, MemoryStorageScope,
    ProcessorDestination, RemoteProcessingAuthority, validate_memory_processing,
};

/// One concrete store supplied by the trusted mount resolver.
pub struct MountedFactSource<'store> {
    source: MemorySpaceRef<'store>,
    store: &'store FactStore,
    // Captured at trusted mount resolution, not on a later model request.
    // Generic recall remains independent of this stricter claim path.
    native_directory: Option<NativeClaimDirectory>,
}

/// Keep the actual directory descriptors alive across the selective read.
/// The resolver still owns authorization and the ancestry of the root.
pub(crate) struct NativeClaimDirectory {
    root_path: PathBuf,
    pub(crate) root: File,
    facts: File,
}
impl NativeClaimDirectory {
    pub(crate) fn open(store: &FactStore) -> io::Result<Self> {
        let path = store.path_for("native-claim-mount")
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        let root_path = path.parent().and_then(Path::parent)
            .ok_or(io::ErrorKind::InvalidInput)?.to_path_buf();
        if !root_path.is_absolute() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let root = File::from(harw_fsutil::open_dir_nofollow(&root_path)?);
        harw_fsutil::ensure_owned_directory(&root)?;
        let facts = harw_fsutil::open_dir_at(root.as_fd(), Path::new("facts"))?;
        harw_fsutil::ensure_owned_directory(&facts)?;
        let pinned = Self { root_path, root, facts };
        pinned.check_current()?;
        Ok(pinned)
    }

    /// Local physical identity for comparing descriptive observations. This
    /// is not a storage-node identity, a grant or an authenticated signature.
    pub(crate) fn observation_custody(&self) -> io::Result<harw_types::ContentDigest> {
        use std::os::unix::ffi::OsStrExt;
        self.check_current()?;
        let root = self.root.metadata()?;
        let facts = self.facts.metadata()?;
        let path = self.root_path.as_os_str().as_bytes();
        let mut bytes = b"harw.memory.local-feedback-custody/v1".to_vec();
        bytes.extend_from_slice(&(path.len() as u64).to_le_bytes());
        bytes.extend_from_slice(path);
        for value in [root.dev(), root.ino(), facts.dev(), facts.ino()] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        self.check_current()?;
        Ok(harw_types::ContentDigest::of(&bytes))
    }

    pub(crate) fn check_current(&self) -> io::Result<()> {
        harw_fsutil::ensure_owned_directory(&self.root)?;
        harw_fsutil::ensure_owned_directory(&self.facts)?;
        let current = File::from(harw_fsutil::open_dir_nofollow(&self.root_path)?);
        harw_fsutil::ensure_owned_directory(&current)?;
        let before = self.root.metadata()?;
        let after = current.metadata()?;
        if (before.dev(), before.ino()) != (after.dev(), after.ino())
            || !harw_fsutil::same_file_at(current.as_fd(), Path::new("facts"), &self.facts)?
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    fn check_record(&self, relative: &Path, record: &File) -> io::Result<()> {
        self.check_current()?;
        harw_fsutil::ensure_private_regular(record)?;
        if record.metadata()?.nlink() != 1
            || !harw_fsutil::same_file_at(self.facts.as_fd(), relative, record)?
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    pub(crate) fn read(&self, relative: &Path) -> io::Result<(File, Vec<u8>, ClaimFileVersion)> {
        self.check_current()?;
        let record = harw_fsutil::open_beneath(
            self.facts.as_fd(), relative, harw_fsutil::OpenMode::read_only(),
        )?;
        let (bytes, version) = self.read_snapshot(relative, &record)?;
        Ok((record, bytes, version))
    }

    pub(crate) fn read_snapshot(&self, relative: &Path, mut record: &File)
        -> io::Result<(Vec<u8>, ClaimFileVersion)>
    {
        self.check_record(relative, record)?;
        let before = ClaimFileVersion::of(record)?;
        record.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        (&mut record).take(crate::facts::MAX_RECALL_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > crate::facts::MAX_RECALL_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.check_record(relative, record)?;
        if ClaimFileVersion::of(record)? != before || before.len != bytes.len() as u64 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((bytes, before))
    }
}

/// A descriptor may retain its identity while a writer changes its content.
/// Include change and modification times, and compare the bounded bytes too.
/// This fences the two observation points, not all future filesystem writes.
#[derive(PartialEq, Eq)]
pub(crate) struct ClaimFileVersion {
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}
impl ClaimFileVersion {
    fn of(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        Ok(Self {
            len: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

/// Physical custody of an actual local project store installed by the
/// runtime. No node name is synthesized, and no read, disclosure, processor
/// or learning grant is implied. This proof deliberately exposes no fact.
pub struct LocalFactMountCustody {
    store: std::sync::Arc<FactStore>,
    directory: NativeClaimDirectory,
    expected_root: PathBuf,
    expected_origin: crate::project_part::OriginLabel,
}
impl LocalFactMountCustody {
    /// Capture the exact already opened store, independently identified by
    /// its owner. No directory is created or remounted on later checks.
    pub fn pin(
        store: std::sync::Arc<FactStore>,
        expected_root: &Path,
        expected_origin: &crate::project_part::OriginLabel,
    ) -> Option<Self> {
        if store.scope() != crate::FactScope::Project
            || !matches!(expected_origin, crate::project_part::OriginLabel::Project(_))
            || store.origin_label() != Some(expected_origin)
        {
            return None;
        }
        let directory = NativeClaimDirectory::open(&store).ok()?;
        if directory.root_path.as_path() != expected_root {
            return None;
        }
        Some(Self { store, directory, expected_root: expected_root.to_path_buf(),
            expected_origin: expected_origin.clone() })
    }

    /// Check that the originally mounted store remains attached. A caller
    /// still needs its own live session, part, permission and model lease.
    pub fn is_current(&self) -> bool {
        self.store.scope() == crate::FactScope::Project
            && self.store.origin_label() == Some(&self.expected_origin)
            && self.directory.root_path == self.expected_root
            && self.directory.check_current().is_ok()
    }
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

/// Bounded, text-free local observation of an automatically recallable fact.
/// A digest is a revision fence, not proof that the fact is true.
#[derive(Debug, Clone, PartialEq)]
pub struct NativeRecallMetadata {
    pub revision: harw_types::ContentDigest,
    pub fact_type: crate::FactType,
    pub updated: time::OffsetDateTime,
    pub confidence: f32,
}

/// A separately authorized literal claim for local MemoryReview only. The
/// byte range refers to the decoded fact body, not the Markdown file. The
/// expected digest covers exactly those bytes without normalization.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct NativeClaimSelection {
    pub revision: harw_types::ContentDigest,
    pub start: usize,
    pub end: usize,
    pub content: harw_types::ContentDigest,
}

/// The exact scope/selector/selection that the live owner must authorize
/// for the MemoryReview literal-claim purpose. A metadata or generic recall
/// grant does not establish this separate permission.
pub struct NativeClaimCheck<'a> {
    pub source: MemorySpaceRef<'a>,
    pub name: &'a str,
    pub record: harw_types::ContentDigest,
    pub selection: NativeClaimSelection,
}

/// A read-only local claim, not a subject identity, independent evidence,
/// truth assertion, model-dispatch grant or learning receipt. No Debug or
/// serialization of literal text. The consumer must re-read on dispatch.
pub struct NativeClaimLiteral {
    record: harw_types::ContentDigest,
    selection: NativeClaimSelection,
    literal: String,
}
impl NativeClaimLiteral {
    pub fn record(&self) -> harw_types::ContentDigest { self.record }
    pub fn revision(&self) -> harw_types::ContentDigest { self.selection.revision }
    pub fn content(&self) -> harw_types::ContentDigest { self.selection.content }
    pub fn literal(&self) -> &str { &self.literal }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeClaimRefusal {
    Unreadable,
    Denied,
    Stale,
    InvalidSelection,
}

const MAX_NATIVE_CLAIM_BYTES: usize = 1024;

/// Outcome of an independent trusted runtime recheck of this exact fact
/// revision. Model confidence and repeated usage are not evidence. The
/// verifier must resolve the actual result and its content digest rather than
/// grant truth from a claim, user/model-supplied digest or a cached verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeFactRevalidation {
    Corroborated {
        revision: harw_types::ContentDigest,
        evidence: harw_types::ContentDigest,
    },
    Contradicted {
        revision: harw_types::ContentDigest,
        evidence: harw_types::ContentDigest,
    },
    Unverified,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeReviewRefusal {
    Unreadable,
    Stale,
    Contradicted,
    Unverified,
}
/// A normal outcome that independent current evidence corroborated or
/// contradicted. Missing evidence is deliberately not a third learned label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeEvidenceVerdict {
    Corroborated,
    Contradicted,
}

/// In-process experience observation of one exact mounted fact revision.
/// Both the positive and negative outcome are useful for later review. The
/// mount/record binding is kept private, not logged or serialized, and the
/// digests are revision/evidence references, not grants. This is historical
/// once returned; a consumer must revalidate current authorization, binding,
/// revision and evidence before accepting it. No fact or confidence is changed.
#[derive(Clone, PartialEq, Eq)]
pub struct NativeEvidenceObservation {
    scope: MemoryStorageScope,
    owner: String,
    space: String,
    storage_node: String,
    selector: String,
    revision: harw_types::ContentDigest,
    evidence: harw_types::ContentDigest,
    verdict: NativeEvidenceVerdict,
}
impl fmt::Debug for NativeEvidenceObservation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NativeEvidenceObservation")
            .field("verdict", &self.verdict)
            .finish_non_exhaustive()
    }
}
impl NativeEvidenceObservation {
    pub fn revision(&self) -> harw_types::ContentDigest {
        self.revision
    }
    pub fn evidence(&self) -> harw_types::ContentDigest {
        self.evidence
    }
    pub fn verdict(&self) -> NativeEvidenceVerdict {
        self.verdict
    }

    /// Exact mount and selector comparison for a trusted consumer, not an
    /// authorization check. Even identical revision bytes in two scopes
    /// cannot carry one another's observation.
    pub fn matches_source(&self, source: MemorySpaceRef<'_>, selector: &str) -> bool {
        self.scope == source.scope
            && self.owner == source.owner
            && self.space == source.space
            && self.storage_node == source.storage_node
            && self.selector == selector
    }
}

/// A currently corroborated observation can be presented for review. This is
/// NOT a write permit or a persistent learning receipt. A later accept path
/// must repeat the same currentness/authority checks.
#[derive(Debug, Clone, PartialEq)]
pub struct NativeReviewCandidate {
    // Keep the exact, redacted source binding when crossing the native
    // review boundary. Identical bytes can belong to distinct owners.
    observation: NativeEvidenceObservation,
}
impl NativeReviewCandidate {
    pub fn revision(&self) -> harw_types::ContentDigest {
        self.observation.revision()
    }
    pub fn evidence(&self) -> harw_types::ContentDigest {
        self.observation.evidence()
    }

    /// Historical direct evidence for this revision, never a read grant.
    /// Source identifiers remain private even for a successful review.
    pub fn observation(&self) -> &NativeEvidenceObservation {
        &self.observation
    }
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
        let native_directory = (store.scope() == crate::FactScope::Project)
            .then(|| NativeClaimDirectory::open(store).ok()).flatten();
        Ok(Self { source, store, native_directory })
    }

    /// Local compiled specialist: one selected own-project record, exact
    /// storage node and current authenticated read grant. No remote route,
    /// arbitrary paths, private text, source claims or new write authority.
    /// The caller must revalidate this revision and its grant at use time.
    pub fn read_native_metadata<'turn>(
        &self,
        name: &str,
        execution_node: &str,
        mut current_access: impl FnMut(MemorySpaceRef<'store>, &str) -> Option<CurrentFactAccess<'turn>>,
    ) -> Result<Option<NativeRecallMetadata>, MountedFactError> {
        if self.source.scope != MemoryStorageScope::LegacyFacts(crate::FactScope::Project) {
            return Err(MountedFactError::ScopeMismatch);
        }
        if execution_node != self.source.storage_node {
            return Err(MountedFactError::ProcessingDenied(
                MemoryProcessingDenial::LocalStorageBoundary,
            ));
        }
        let mut revalidate = || {
            current_access(self.source, name).ok_or(MountedFactError::ReadDenied)?;
            validate_memory_processing(
                self.source,
                execution_node,
                MemoryProcessingMode::LocalOnly,
                ProcessorDestination::InProcess,
                None,
            )
            .map_err(MountedFactError::ProcessingDenied)
        };
        revalidate()?;
        let Some(origin) = self.store.origin_label().filter(|origin|
            matches!(origin, crate::project_part::OriginLabel::Project(_))) else {
            revalidate()?;
            return Ok(None);
        };
        let path = self.store.path_for(name).map_err(MountedFactError::Store)?;
        let directory = self.native_directory.as_ref().ok_or(MountedFactError::ReadDenied)?;
        let relative = PathBuf::from(format!("{name}.md"));
        let opened = directory.read(&relative);
        revalidate()?;
        let (descriptor, bytes, version) = match opened {
            Ok(record) => record,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(MountedFactError::Store(MemoryError::Io {
                path: path.clone(), source,
            })),
        };
        // The metadata path feeds a model too. Do not retain an old record
        // merely because the same inode still exists after reauthorization.
        let (current, current_version) = directory.read_snapshot(&relative, &descriptor)
            .map_err(|source| MountedFactError::Store(MemoryError::Io { path, source }))?;
        if bytes != current || version != current_version {
            return Err(MountedFactError::ReadDenied);
        }
        Ok(FactStore::decode_mounted_native_recall(
            name, &bytes, origin, time::OffsetDateTime::now_utc(),
        ).map(|s| NativeRecallMetadata {
            revision: s.digest(),
            fact_type: s.fact().fact_type,
            updated: s.fact().updated,
            confidence: s.fact().confidence,
        }))
    }

    /// Read one explicitly selected literal from the very same bounded,
    /// canonically decoded own-project bytes as its full record revision.
    /// Only the trusted, current local MemoryReview owner may authorize the
    /// exact selector, revision, literal digest and byte range. No generic
    /// `CurrentFactAccess` callback or remote processing route is accepted.
    /// This intentionally never attaches producer/provenance or a subject
    /// identity; these must come from separate trusted ownership records.
    pub fn read_native_claim(
        &self,
        name: &str,
        execution_node: &str,
        selection: NativeClaimSelection,
        mut current_claim_access: impl FnMut(&NativeClaimCheck<'_>) -> bool,
    ) -> Result<NativeClaimLiteral, NativeClaimRefusal> {
        if self.source.scope != MemoryStorageScope::LegacyFacts(crate::FactScope::Project)
            || execution_node != self.source.storage_node
            || validate_memory_processing(self.source, execution_node,
                MemoryProcessingMode::LocalOnly, ProcessorDestination::InProcess, None).is_err()
        {
            return Err(NativeClaimRefusal::Denied);
        }
        if !FactStore::is_valid_name(name)
            || selection.revision.as_bytes() == &[0; 32]
            || selection.content.as_bytes() == &[0; 32]
            || !selection.end.checked_sub(selection.start)
                .is_some_and(|len| (1..=MAX_NATIVE_CLAIM_BYTES).contains(&len))
        {
            return Err(NativeClaimRefusal::InvalidSelection);
        }
        // A storage-node move cannot create a new logical fact record. Node
        // residency remains part of the live authorization, not record ID.
        let identity = serde_json::to_vec(&("harw.memory.project-fact-record/v1",
            self.source.owner, self.source.space, name))
            .map_err(|_| NativeClaimRefusal::Unreadable)?;
        let record = harw_types::ContentDigest::of(&identity);
        let check = NativeClaimCheck { source: self.source, name, record, selection };
        if !current_claim_access(&check) { return Err(NativeClaimRefusal::Denied); }
        let directory = self.native_directory.as_ref().ok_or(NativeClaimRefusal::Unreadable)?;
        let relative = PathBuf::from(format!("{name}.md"));
        let opened = directory.read(&relative);
        if !current_claim_access(&check) { return Err(NativeClaimRefusal::Denied); }
        let (descriptor, bytes, version) = opened.map_err(|_| NativeClaimRefusal::Unreadable)?;
        // A grant callback can itself cross a scheduling boundary. Recheck
        // the original descriptor, directory and bounded content after it.
        // An in-place write does not create a new inode.
        let (current_bytes, current_version) = directory.read_snapshot(&relative, &descriptor)
            .map_err(|_| NativeClaimRefusal::Unreadable)?;
        if current_bytes != bytes || current_version != version {
            return Err(NativeClaimRefusal::Stale);
        }
        let origin = self.store.origin_label().ok_or(NativeClaimRefusal::Unreadable)?;
        let snapshot = FactStore::decode_mounted_native_recall(
            name, &bytes, origin, time::OffsetDateTime::now_utc(),
        ).ok_or(NativeClaimRefusal::Unreadable)?;
        if snapshot.digest() != selection.revision { return Err(NativeClaimRefusal::Stale); }
        let literal = snapshot.fact().body.get(selection.start..selection.end)
            .filter(|text| !text.trim().is_empty())
            .ok_or(NativeClaimRefusal::InvalidSelection)?;
        if harw_types::ContentDigest::of(literal.as_bytes()) != selection.content {
            return Err(NativeClaimRefusal::Stale);
        }
        Ok(NativeClaimLiteral { record, selection, literal: literal.to_owned() })
    }

    /// A native advisor may propose a previously observed fact revision, but
    /// both independently corroborated and contradicted results can inform
    /// experience processing, but neither itself authorizes a write.
    /// Both fact reads use the existing exact same-node mount and current
    /// caller checks. The host-provided verifier is the independent evidence
    /// boundary; it may not be implemented by the model itself. No writes,
    /// grants, promotion, or claims of truth are made here.
    pub fn observe_native_revalidation<'turn>(
        &self,
        name: &str,
        execution_node: &str,
        observed: harw_types::ContentDigest,
        mut current_access: impl FnMut(MemorySpaceRef<'store>, &str) -> Option<CurrentFactAccess<'turn>>,
        verify: impl FnOnce(&NativeRecallMetadata) -> NativeFactRevalidation,
    ) -> Result<NativeEvidenceObservation, NativeReviewRefusal> {
        let load = |access: &mut _| {
            self.read_native_metadata(name, execution_node, access)
                .map_err(|_| NativeReviewRefusal::Unreadable)?
                .ok_or(NativeReviewRefusal::Unreadable)
        };
        let before = load(&mut current_access)?;
        if before.revision != observed {
            return Err(NativeReviewRefusal::Stale);
        }
        let result = verify(&before);
        let after = load(&mut current_access)?;
        if after.revision != observed {
            return Err(NativeReviewRefusal::Stale);
        }
        let (revision, evidence, verdict) = match result {
            NativeFactRevalidation::Corroborated { revision, evidence } => {
                (revision, evidence, NativeEvidenceVerdict::Corroborated)
            }
            NativeFactRevalidation::Contradicted { revision, evidence } => {
                (revision, evidence, NativeEvidenceVerdict::Contradicted)
            }
            NativeFactRevalidation::Unverified => return Err(NativeReviewRefusal::Unverified),
        };
        if revision != observed {
            return Err(NativeReviewRefusal::Stale);
        }
        if evidence == observed || evidence.as_bytes() == &[0; 32] {
            return Err(NativeReviewRefusal::Unverified);
        }
        Ok(NativeEvidenceObservation {
            scope: self.source.scope,
            owner: self.source.owner.to_owned(),
            space: self.source.space.to_owned(),
            storage_node: self.source.storage_node.to_owned(),
            selector: name.to_owned(),
            revision: observed,
            evidence,
            verdict,
        })
    }

    /// Preserve the existing positive review gate. A verified contradiction
    /// is an observation to investigate, never a positive review candidate.
    pub fn review_native_observation<'turn>(
        &self,
        name: &str,
        execution_node: &str,
        observed: harw_types::ContentDigest,
        current_access: impl FnMut(MemorySpaceRef<'store>, &str) -> Option<CurrentFactAccess<'turn>>,
        verify: impl FnOnce(&NativeRecallMetadata) -> NativeFactRevalidation,
    ) -> Result<NativeReviewCandidate, NativeReviewRefusal> {
        let observation = self.observe_native_revalidation(
            name,
            execution_node,
            observed,
            current_access,
            verify,
        )?;
        if observation.verdict() != NativeEvidenceVerdict::Corroborated {
            return Err(NativeReviewRefusal::Contradicted);
        }
        Ok(NativeReviewCandidate { observation })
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
    fn native_metadata_requires_current_exact_local_read_and_normal_origin() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("store"))?;
        let origin = crate::project_part::OriginLabel::Project(
            crate::project_part::ProjectId::parse(&"a".repeat(32)).map_err(ctx("id"))?,
        );
        let store = FactStore::open(root.path(), FactScope::Project)
            .map_err(ctx("open"))?
            .with_origin(origin);
        let fact = Fact {
            name: "allowed-note".into(),
            description: "PRIVATE_DESCRIPTION".into(),
            fact_type: FactType::Decision,
            scope: FactScope::Project,
            created: OffsetDateTime::UNIX_EPOCH,
            updated: OffsetDateTime::UNIX_EPOCH,
            confidence: 0.75,
            sources: vec!["file:PRIVATE_SOURCE".into()],
            tags: vec!["PRIVATE_TAG".into()],
            body: "PRIVATE_BODY".into(),
        };
        use crate::facts::{FactTerms, Sensitivity};
        store
            .write_with_terms(
                &fact,
                FactTerms {
                    sensitivity: Sensitivity::Normal,
                    valid_until: None,
                },
            )
            .map_err(ctx("normal"))?;
        let mounted =
            MountedFactSource::from_verified_mount(SOURCE, &store).map_err(ctx("mount"))?;
        let allow = |source, name: &str| {
            (source == SOURCE && name == "allowed-note")
                .then_some(CurrentFactAccess { processor: None })
        };
        let m = mounted
            .read_native_metadata("allowed-note", SOURCE.storage_node, allow)
            .map_err(ctx("read"))?
            .ok_or(TestError::Missing("metadata"))?;
        assert_eq!(m.fact_type, FactType::Decision);
        assert_eq!(m.confidence, 0.75);
        assert!(!format!("{m:?}").contains("PRIVATE_"));
        assert_eq!(
            m.revision,
            harw_types::ContentDigest::of(
                &std::fs::read(store.path_for("allowed-note").map_err(ctx("path"))?)
                    .map_err(ctx("bytes"))?
            )
        );
        assert!(matches!(
            mounted.read_native_metadata("allowed-note", "foreign-node", |_, _| panic!(
                "no read on foreign node"
            )),
            Err(MountedFactError::ProcessingDenied(
                MemoryProcessingDenial::LocalStorageBoundary
            ))
        ));
        assert!(matches!(
            mounted.read_native_metadata("other-note", SOURCE.storage_node, allow),
            Err(MountedFactError::ReadDenied)
        ));
        let mut checks = 0;
        assert!(matches!(
            mounted.read_native_metadata("allowed-note", SOURCE.storage_node, |source, name| {
                checks += 1;
                if checks == 1 {
                    allow(source, name)
                } else {
                    None
                }
            }),
            Err(MountedFactError::ReadDenied)
        ));
        assert_eq!(checks, 2);
        // A metadata-only model still needs the exact mounted object and
        // live revision; no path reopen after a grant callback.
        let record_path = store.path_for("allowed-note").map_err(ctx("path"))?;
        let original = std::fs::read(&record_path).map_err(ctx("record bytes"))?;
        let mut calls = 0;
        let mut changed = Ok(());
        let stale = mounted.read_native_metadata("allowed-note", SOURCE.storage_node, |source, name| {
            calls += 1;
            if calls == 2 {
                let mut bytes = original.clone();
                bytes[0] ^= 1;
                changed = std::fs::write(&record_path, bytes);
            }
            allow(source, name)
        });
        changed.map_err(ctx("same inode change"))?;
        assert_eq!(calls, 2);
        assert!(matches!(stale, Err(MountedFactError::ReadDenied)));
        std::fs::write(&record_path, &original).map_err(ctx("restore record"))?;
        let facts = record_path.parent().ok_or(TestError::Missing("facts"))?;
        let retired = facts.with_file_name("metadata-retired");
        std::fs::rename(facts, &retired).map_err(ctx("retire directory"))?;
        std::fs::create_dir(facts).map_err(ctx("replacement directory"))?;
        std::fs::copy(retired.join("allowed-note.md"), &record_path).map_err(ctx("copy record"))?;
        assert!(mounted.read_native_metadata("allowed-note", SOURCE.storage_node, allow).is_err());
        let replacement = MountedFactSource::from_verified_mount(SOURCE, &store).map_err(ctx("new mount"))?;
        assert!(replacement.read_native_metadata("allowed-note", SOURCE.storage_node, allow)
            .map_err(ctx("fresh read"))?.is_some());
        std::fs::remove_dir_all(facts).map_err(ctx("remove replacement"))?;
        std::fs::rename(&retired, facts).map_err(ctx("restore directory"))?;

        store
            .write_with_terms(
                &fact,
                FactTerms {
                    sensitivity: Sensitivity::Sensitive,
                    valid_until: None,
                },
            )
            .map_err(ctx("sensitive"))?;
        assert!(
            mounted
                .read_native_metadata("allowed-note", SOURCE.storage_node, allow)
                .map_err(ctx("hidden"))?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn native_literal_claim_matches_exact_current_record_not_generic_recall() -> TestResult {
        use crate::facts::{FactTerms, Sensitivity};
        use harw_types::ContentDigest;
        let root = tempfile::tempdir().map_err(ctx("store"))?;
        let origin = crate::project_part::OriginLabel::Project(
            crate::project_part::ProjectId::parse(&"a".repeat(32)).map_err(ctx("id"))?,
        );
        let store = FactStore::open(root.path(), FactScope::Project)
            .map_err(ctx("open"))?.with_origin(origin);
        let mut fact = Fact {
            name: "allowed-note".into(), description: "not the claim".into(),
            fact_type: FactType::Decision, scope: FactScope::Project,
            created: OffsetDateTime::UNIX_EPOCH, updated: OffsetDateTime::UNIX_EPOCH,
            confidence: 0.75, sources: vec![], tags: vec![],
            body: "ä claim; not released".into(),
        };
        let normal = FactTerms { sensitivity: Sensitivity::Normal, valid_until: None };
        store.write_with_terms(&fact, normal).map_err(ctx("write"))?;
        let mount = MountedFactSource::from_verified_mount(SOURCE, &store).map_err(ctx("mount"))?;
        let revision = mount.read_native_metadata("allowed-note", SOURCE.storage_node, |_, _|
            Some(CurrentFactAccess { processor: None })).map_err(ctx("metadata"))?
            .ok_or(TestError::Missing("metadata"))?.revision;
        let literal = "ä claim";
        let selection = NativeClaimSelection { revision, start: 0, end: literal.len(),
            content: ContentDigest::of(literal.as_bytes()) };
        let allowed = |check: &NativeClaimCheck<'_>| check.source == SOURCE
            && check.name == "allowed-note" && check.selection == selection;
        let result = mount.read_native_claim("allowed-note", SOURCE.storage_node, selection, allowed)
            .map_err(|_| TestError::Missing("claim"))?;
        assert_eq!(result.literal(), literal);
        assert_eq!(result.revision(), revision);
        assert_eq!(result.content(), selection.content);
        assert_ne!(result.record(), revision);
        // Do not mistake unrelated scopes/records or two copies for evidence.
        let moved = MemorySpaceRef { storage_node: "node-b", ..SOURCE };
        let remount = MountedFactSource::from_verified_mount(moved, &store).map_err(ctx("remount"))?;
        let moved_result = remount.read_native_claim("allowed-note", moved.storage_node, selection,
            |check| check.source == moved && check.selection == selection)
            .map_err(|_| TestError::Missing("moved claim"))?;
        assert_eq!(moved_result.record(), result.record());
        assert!(matches!(mount.read_native_claim("allowed-note", "foreign", selection,
            |_| panic!("foreign node must not read")), Err(NativeClaimRefusal::Denied)));
        assert!(matches!(mount.read_native_claim("allowed-note", SOURCE.storage_node, selection,
            |_| false), Err(NativeClaimRefusal::Denied)));
        let mut calls = 0;
        assert!(matches!(mount.read_native_claim("allowed-note", SOURCE.storage_node, selection,
            |check| { calls += 1; calls == 1 && allowed(check) }), Err(NativeClaimRefusal::Denied)));
        assert_eq!(calls, 2);
        let split = NativeClaimSelection { start: 1, ..selection };
        assert!(matches!(mount.read_native_claim("allowed-note", SOURCE.storage_node, split,
            |_| true), Err(NativeClaimRefusal::InvalidSelection)));
        let wrong = NativeClaimSelection { content: ContentDigest::of(b"wrong"), ..selection };
        assert!(matches!(mount.read_native_claim("allowed-note", SOURCE.storage_node, wrong,
            |_| true), Err(NativeClaimRefusal::Stale)));
        let oversized = NativeClaimSelection { end: 1025, ..selection };
        assert!(matches!(mount.read_native_claim("allowed-note", SOURCE.storage_node, oversized,
            |_| panic!("oversized must not read")), Err(NativeClaimRefusal::InvalidSelection)));
        // An identical record in a replacement facts directory is not the
        // originally admitted source, even with its unchanged revision.
        let original = root.path().join("facts");
        let retired = root.path().join("retired-facts");
        std::fs::rename(&original, &retired).map_err(ctx("retire mount"))?;
        std::fs::create_dir(&original).map_err(ctx("replacement directory"))?;
        std::fs::copy(retired.join("allowed-note.md"), original.join("allowed-note.md"))
            .map_err(ctx("identical replacement"))?;
        assert!(matches!(mount.read_native_claim("allowed-note", SOURCE.storage_node, selection,
            allowed), Err(NativeClaimRefusal::Unreadable)));
        let replacement = MountedFactSource::from_verified_mount(SOURCE, &store)
            .map_err(ctx("new mount"))?;
        assert!(replacement.read_native_claim("allowed-note", SOURCE.storage_node, selection,
            allowed).is_ok());
        std::fs::remove_dir_all(&original).map_err(ctx("remove replacement"))?;
        std::fs::rename(&retired, &original).map_err(ctx("restore mount"))?;

        // Replace the exact file inside the post-read authorization callback.
        // Old bytes are not a current observation even if the new copy is identical.
        let record_path = original.join("allowed-note.md");
        let retired_record = original.join("retired.md");
        let mut calls = 0;
        let mut replacement_result = Ok(());
        let stale = mount.read_native_claim("allowed-note", SOURCE.storage_node, selection, |check| {
            calls += 1;
            if calls == 2 {
                replacement_result = std::fs::rename(&record_path, &retired_record)
                    .and_then(|_| std::fs::copy(&retired_record, &record_path).map(|_| ()));
            }
            allowed(check)
        });
        replacement_result.map_err(ctx("replace record during check"))?;
        assert_eq!(calls, 2);
        assert!(matches!(stale, Err(NativeClaimRefusal::Unreadable)));
        std::fs::remove_file(&retired_record).map_err(ctx("remove retired record"))?;

        // A writer can keep the same inode while changing the selected bytes.
        // File identity alone does not prove that the earlier revision is current.
        let original_bytes = std::fs::read(&record_path).map_err(ctx("original bytes"))?;
        let original_inode = std::fs::metadata(&record_path).map_err(ctx("inode"))?.ino();
        let mut calls = 0;
        let mut write_result = Ok(());
        let stale = mount.read_native_claim("allowed-note", SOURCE.storage_node, selection, |check| {
            calls += 1;
            if calls == 2 {
                let mut changed = original_bytes.clone();
                changed[0] ^= 1; // Same length and same inode, different bytes.
                write_result = std::fs::write(&record_path, &changed);
            }
            allowed(check)
        });
        write_result.map_err(ctx("in-place write during check"))?;
        assert_eq!(calls, 2);
        assert_eq!(std::fs::metadata(&record_path).map_err(ctx("same inode"))?.ino(), original_inode);
        assert!(matches!(stale, Err(NativeClaimRefusal::Stale)));
        std::fs::write(&record_path, original_bytes).map_err(ctx("restore record bytes"))?;
        assert!(mount.read_native_claim("allowed-note", SOURCE.storage_node, selection,
            allowed).is_ok());

        fact.body.push_str(" changed");
        store.write_with_terms(&fact, normal).map_err(ctx("revise"))?;
        assert!(matches!(mount.read_native_claim("allowed-note", SOURCE.storage_node, selection,
            allowed), Err(NativeClaimRefusal::Stale)));
        store.write_with_terms(&fact, FactTerms { sensitivity: Sensitivity::Sensitive,
            valid_until: None }).map_err(ctx("sensitive"))?;
        assert!(matches!(mount.read_native_claim("allowed-note", SOURCE.storage_node, selection,
            allowed), Err(NativeClaimRefusal::Unreadable)));
        Ok(())
    }

    #[test]
    fn native_review_denies_contradiction_stale_revision_and_revoked_access() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("store"))?;
        let origin = crate::project_part::OriginLabel::Project(
            crate::project_part::ProjectId::parse(&"a".repeat(32)).map_err(ctx("id"))?,
        );
        let store = FactStore::open(root.path(), FactScope::Project)
            .map_err(ctx("open"))?
            .with_origin(origin.clone());
        let mut fact = Fact {
            name: "allowed-note".into(),
            description: "hypothesis A".into(),
            fact_type: FactType::Fact,
            scope: FactScope::Project,
            created: OffsetDateTime::UNIX_EPOCH,
            updated: OffsetDateTime::UNIX_EPOCH,
            confidence: 0.99,
            sources: vec!["synthetic-source".into()],
            tags: vec![],
            body: "A".into(),
        };
        use crate::facts::{FactTerms, Sensitivity};
        let terms = FactTerms {
            sensitivity: Sensitivity::Normal,
            valid_until: None,
        };
        store
            .write_with_terms(&fact, terms)
            .map_err(ctx("write A"))?;
        let mounted =
            MountedFactSource::from_verified_mount(SOURCE, &store).map_err(ctx("mount"))?;
        fn allow<'a>(source: MemorySpaceRef<'a>, name: &str) -> Option<CurrentFactAccess<'a>> {
            (source == SOURCE && name == "allowed-note")
                .then_some(CurrentFactAccess { processor: None })
        }
        let observed = mounted
            .read_native_metadata("allowed-note", SOURCE.storage_node, allow)
            .map_err(ctx("read A"))?
            .ok_or(TestError::Missing("A"))?
            .revision;
        let evidence = harw_types::ContentDigest::of(b"synthetic independently checked outcome");
        let review = mounted
            .review_native_observation("allowed-note", SOURCE.storage_node, observed, allow, |_| {
                NativeFactRevalidation::Corroborated {
                    revision: observed,
                    evidence,
                }
            })
            .map_err(|_| TestError::Missing("corroborated control"))?;
        assert_eq!(review.revision(), observed);
        assert_eq!(review.evidence(), evidence);
        // Preserve actual negative evidence for experience processing without
        // making it eligible for positive review or rewriting the claim.
        let negative = mounted
            .observe_native_revalidation(
                "allowed-note",
                SOURCE.storage_node,
                observed,
                allow,
                |_| NativeFactRevalidation::Contradicted {
                    revision: observed,
                    evidence,
                },
            )
            .map_err(|_| TestError::Missing("verified contradiction"))?;
        assert_eq!(negative.verdict(), NativeEvidenceVerdict::Contradicted);
        assert_eq!(negative.revision(), observed);
        assert_eq!(negative.evidence(), evidence);
        assert!(negative.matches_source(SOURCE, "allowed-note"));
        assert!(!negative.matches_source(SOURCE, "other-note"));
        assert!(!negative.matches_source(
            MemorySpaceRef {
                owner: "foreign",
                ..SOURCE
            },
            "allowed-note"
        ));
        assert!(!format!("{negative:?}").contains("allowed-note"));
        let positive = mounted
            .observe_native_revalidation(
                "allowed-note",
                SOURCE.storage_node,
                observed,
                allow,
                |_| NativeFactRevalidation::Corroborated {
                    revision: observed,
                    evidence,
                },
            )
            .map_err(|_| TestError::Missing("verified corroboration"))?;
        assert_eq!(positive.verdict(), NativeEvidenceVerdict::Corroborated);
        assert_eq!(positive.revision(), observed);
        assert_eq!(review.observation(), &positive);
        assert_ne!(review.observation(), &negative);
        assert_eq!(
            mounted.observe_native_revalidation(
                "allowed-note",
                SOURCE.storage_node,
                observed,
                allow,
                |_| NativeFactRevalidation::Contradicted {
                    revision: observed,
                    evidence: observed
                }
            ),
            Err(NativeReviewRefusal::Unverified)
        );
        assert_eq!(
            mounted.observe_native_revalidation(
                "allowed-note",
                SOURCE.storage_node,
                observed,
                allow,
                |_| NativeFactRevalidation::Unverified
            ),
            Err(NativeReviewRefusal::Unverified)
        );
        assert_eq!(
            mounted.review_native_observation(
                "allowed-note",
                SOURCE.storage_node,
                observed,
                allow,
                |_| NativeFactRevalidation::Contradicted {
                    revision: observed,
                    evidence
                }
            ),
            Err(NativeReviewRefusal::Contradicted)
        );
        assert_eq!(
            mounted.review_native_observation(
                "allowed-note",
                SOURCE.storage_node,
                observed,
                allow,
                |_| NativeFactRevalidation::Unverified
            ),
            Err(NativeReviewRefusal::Unverified)
        );
        assert_eq!(
            mounted.review_native_observation(
                "allowed-note",
                SOURCE.storage_node,
                observed,
                allow,
                |_| NativeFactRevalidation::Corroborated {
                    revision: evidence,
                    evidence
                }
            ),
            Err(NativeReviewRefusal::Stale)
        );
        assert_eq!(
            mounted.review_native_observation(
                "allowed-note",
                SOURCE.storage_node,
                observed,
                allow,
                |_| NativeFactRevalidation::Corroborated {
                    revision: observed,
                    evidence: observed
                }
            ),
            Err(NativeReviewRefusal::Unverified)
        );
        let live = std::cell::Cell::new(true);
        assert_eq!(
            mounted.review_native_observation(
                "allowed-note",
                SOURCE.storage_node,
                observed,
                |source, name| if live.get() {
                    allow(source, name)
                } else {
                    None
                },
                |_| {
                    live.set(false);
                    NativeFactRevalidation::Corroborated {
                        revision: observed,
                        evidence,
                    }
                }
            ),
            Err(NativeReviewRefusal::Unreadable)
        );
        let changed = mounted.review_native_observation(
            "allowed-note",
            SOURCE.storage_node,
            observed,
            allow,
            |_| {
                fact.body = "B".into();
                if store.write_with_terms(&fact, terms).is_err() {
                    return NativeFactRevalidation::Unverified;
                }
                NativeFactRevalidation::Corroborated {
                    revision: observed,
                    evidence,
                }
            },
        );
        assert_eq!(changed, Err(NativeReviewRefusal::Stale));
        assert_eq!(
            mounted.review_native_observation(
                "allowed-note",
                SOURCE.storage_node,
                observed,
                allow,
                |_| panic!("old revision must not be re-used")
            ),
            Err(NativeReviewRefusal::Stale)
        );
        drop(mounted);
        drop(store);
        let reopened = FactStore::open_existing(root.path(), FactScope::Project)
            .map_err(ctx("reopen"))?
            .with_origin(origin);
        let mounted =
            MountedFactSource::from_verified_mount(SOURCE, &reopened).map_err(ctx("remount"))?;
        let b = mounted
            .read_native_metadata("allowed-note", SOURCE.storage_node, allow)
            .map_err(ctx("read B"))?
            .ok_or(TestError::Missing("B"))?;
        assert_ne!(b.revision, review.revision());
        assert_eq!(review.revision(), observed);
        assert_eq!(negative.revision(), observed);
        assert_ne!(negative.revision(), b.revision);
        assert_eq!(
            mounted.observe_native_revalidation(
                "allowed-note",
                SOURCE.storage_node,
                observed,
                allow,
                |_| panic!("historical negative does not authorize a new revision")
            ),
            Err(NativeReviewRefusal::Stale)
        );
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
