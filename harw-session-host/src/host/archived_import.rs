//! Internal host-owned, scope-checked inclusive archive import.
//! No new wire methods, client-supplied roles, model, runtime open, or tools.

use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use harw_session_store::{RecordKind, TranscriptRecord, TranscriptStore};
use harw_types::ApprovalActor;
use serde_json::json;

use super::*;
use crate::archived_fork::{
    ArchivedCheckpointV1, ArchivedForkError, ArchivedPrefixV1, ArchivedRowV1,
    ArchivedSourceFenceV1, capture_checkpoint_v1, export_inclusive_guarded_v1,
};
use crate::index::ResolvedProject;
use crate::record::{
    ARCHIVE_PUBLICATION_MARKER, ArchivePublicationIntent, CreatorExecutionBinding,
};

// No own picture count: the exported prefix already bounds the number of
// references, and their bytes are bounded here.
const MAX_ARCHIVE_MEDIA_BYTES: u64 = 16 * 1024 * 1024;

/// Non-serializable server-owned capability. No caller can use a replay
/// cursor or construct this type from device-provided JSON.
pub(super) struct IssuedArchiveTicket {
    source: SessionId,
    revision: ArchivedCheckpointV1,
    scope: ArchiveSourceScope,
    principal: String,
    requester_tenant: Option<TenantId>,
    actor: ApprovalActor,
    binding: CreatorExecutionBinding,
    epoch: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ArchiveSourceScope {
    root: PathBuf,
    thread: harw_types::ThreadRef,
    tenant: Option<TenantId>,
    generation: u32,
    owner: String,
    project: Option<ResolvedProject>,
    /// The isolated project part the source is bound to; the copy joins it.
    part: Option<harw_session_store::PartId>,
}

impl HostConnection {
    /// Current authenticated source proof for a specific archived media read.
    /// Page/fork/preview all use the same server-owned receipt and ACL.
    pub(super) async fn archive_preview_checkpoint(
        &self,
        source: &SessionId,
        checkpoint_id: &str,
    ) -> Result<ArchivedCheckpointV1, HostError> {
        let (_, ticket) = self.authorized_checkpoint(source, checkpoint_id).await?;
        self.validate_archive_ticket(&ticket)?;
        Ok(ticket.revision)
    }

    /// Issue an exact retained-prefix capability using an existing active
    /// source writer's post-sync fence; a position alone never proves custody.
    pub(super) async fn issue_archive_ticket(
        &self,
        session: &SessionId,
        revision: NonZeroU64,
    ) -> Result<IssuedArchiveTicket, HostError> {
        let scope = self.archive_source_scope(session)?;
        let published = self
            .host
            .driver
            .archive_published_head(session)?
            .ok_or_else(|| HostError::Denied("archive has no verified writer checkpoint".into()))?;
        if revision > published {
            return Err(HostError::Denied(
                "archive revision is not committed".into(),
            ));
        }
        let source = session.clone();
        let root = scope.root.clone();
        let checkpoint = tokio::task::spawn_blocking(move || {
            capture_checkpoint_v1(&TranscriptStore::new(&root), &source, revision)
        })
        .await
        .map_err(|_| HostError::Storage("archive checkpoint reader stopped".into()))?
        .map_err(archive_error)?;
        if checkpoint.thread() != &scope.thread
            || self.archive_source_scope(session)? != scope
            || self
                .host
                .driver
                .archive_published_head(session)?
                .is_none_or(|head| head < revision)
        {
            return Err(HostError::Denied("archive source scope changed".into()));
        }
        Ok(IssuedArchiveTicket {
            source: session.clone(),
            revision: checkpoint,
            scope,
            principal: self.identity.principal.id().to_owned(),
            requester_tenant: self.identity.tenant.clone(),
            actor: self.identity.actor.clone(),
            binding: CreatorExecutionBinding::from_identity(&self.identity),
            epoch: self.host.epoch,
        })
    }

    /// Fixture entry without a durable operation. The product uses `fork_inclusive_wire`.
    #[cfg(test)]
    pub(super) async fn import_archive_ticket(
        &self,
        ticket: &IssuedArchiveTicket,
        row: &ArchivedRowV1,
        title: Option<&str>,
    ) -> Result<SessionSummary, HostError> {
        self.validate_archive_ticket(ticket)?;
        let source = ticket.source.clone();
        let root = ticket.scope.root.clone();
        let checkpoint = ticket.revision.clone();
        let row = row.clone();
        let driver = Arc::clone(&self.host.driver);
        let (prefix, source_fence) = tokio::task::spawn_blocking(move || {
            let (prefix, source_fence) = export_inclusive_guarded_v1(
                &TranscriptStore::new(&root),
                &source,
                &checkpoint,
                &row,
            )
            .map_err(archive_error)?;
            // Verify only source-member refs in this driver's prompt store,
            // not the process-global reader nor any client-supplied refs.
            validate_archive_media(driver.as_ref(), &prefix)?;
            Ok::<_, HostError>((prefix, source_fence))
        })
        .await
        .map_err(|_| HostError::Storage("archive snapshot reader stopped".into()))??;
        self.validate_archive_ticket(ticket)?;
        self.commit_archive_destination(ticket, prefix, source_fence, title)
    }

    fn archive_source_scope(&self, id: &SessionId) -> Result<ArchiveSourceScope, HostError> {
        self.fork_source_scope(id, false)
    }

    // Direct Fork also supported an attached read-only profile-view source.
    // This does not adopt it or grant archive/checkpoint authority.
    fn fork_source_scope(
        &self,
        id: &SessionId,
        allow_profile_view: bool,
    ) -> Result<ArchiveSourceScope, HostError> {
        self.granted()?;
        if self.host.is_draining() || self.identity.agent.is_some() {
            return Err(HostError::Denied(
                "archive unavailable for this caller".into(),
            ));
        }
        let share = self.profile_target(id)?;
        let source = self.observed_slot(id)?;
        let (tenant, generation, owner) = {
            let state = source.lock()?;
            if (!allow_profile_view && state.ephemeral)
                || state.record.tenant != self.identity.tenant
            {
                return Err(HostError::NotFound);
            }
            (
                state.record.tenant.clone(),
                state.record.generation,
                state.record.owner_principal.clone(),
            )
        };
        let binding = self.host.driver.archive_journal_binding(id)?;
        let root = std::fs::canonicalize(&binding.root)?;
        if root != std::fs::canonicalize(share.index.sessions_root())? {
            return Err(HostError::Denied(
                "archive transcript store does not match source profile".into(),
            ));
        }
        let part = harw_session_store::session_part(&root, id)?;
        let project = match meta::load(&root, id)? {
            Some(source_meta) if source_meta.project_key.is_some() => {
                let key = source_meta
                    .project_key
                    .filter(|key| !key.is_empty())
                    .ok_or(HostError::NotFound)?;
                // resolve_project can create a directory on both supported
                // backends. Archive issue/describe must not recreate a removed
                // project; workdir proves it already exists in this profile.
                let workdir = share.index.workdir(id)?.ok_or(HostError::NotFound)?;
                if source_meta.project_root.as_deref() != Some(workdir.as_path()) {
                    return Err(HostError::Denied(
                        "archive source project does not match profile".into(),
                    ));
                }
                Some(ResolvedProject {
                    project_key: key.clone(),
                    project_root: workdir,
                    label: key,
                })
            }
            _ => None,
        };
        Ok(ArchiveSourceScope {
            root,
            thread: binding.thread,
            tenant,
            generation,
            owner,
            project,
            part,
        })
    }

    fn validate_archive_ticket(&self, ticket: &IssuedArchiveTicket) -> Result<(), HostError> {
        self.granted()?;
        if ticket.epoch != self.host.epoch
            || ticket.principal != self.identity.principal.id()
            || ticket.requester_tenant != self.identity.tenant
            || ticket.actor != self.identity.actor
            || ticket.binding != CreatorExecutionBinding::from_identity(&self.identity)
            || self.archive_source_scope(&ticket.source)? != ticket.scope
        {
            return Err(HostError::NotFound);
        }
        Ok(())
    }

    /// Fixture entry without a durable operation. The product uses `fork_inclusive_wire`.
    #[cfg(test)]
    fn commit_archive_destination(
        &self,
        ticket: &IssuedArchiveTicket,
        prefix: ArchivedPrefixV1,
        source_fence: ArchivedSourceFenceV1,
        title: Option<&str>,
    ) -> Result<SessionSummary, HostError> {
        self.commit_archive_to(
            ticket,
            prefix,
            source_fence,
            &ArchiveDestination {
                id: SessionId::new(),
                transaction: SessionId::new(),
                at: jiff::Timestamp::now(),
            },
            title,
        )
    }

    fn commit_archive_to(
        &self,
        ticket: &IssuedArchiveTicket,
        prefix: ArchivedPrefixV1,
        source_fence: ArchivedSourceFenceV1,
        destination: &ArchiveDestination,
        title: Option<&str>,
    ) -> Result<SessionSummary, HostError> {
        let target = destination.id.clone();
        let mut record = self.new_record(target.clone(), title, None, ticket.scope.tenant.clone());
        record.created_at = destination.at;
        record.updated_at = destination.at;
        record.agent = self
            .observed_slot(&ticket.source)?
            .lock()?
            .record
            .agent
            .clone();

        let binding = self.host.driver.archive_journal_binding(&target)?;
        if std::fs::canonicalize(binding.root)? != ticket.scope.root {
            return Err(HostError::Denied(
                "archive target store does not match source profile".into(),
            ));
        }
        // The binding decides where every file of the target lives, so it comes
        // before the first path. Repeating it for the same target is harmless.
        self.steering_share()?
            .index
            .bind_fork(&ticket.source, &target)?;
        let store = TranscriptStore::new(&ticket.scope.root);
        if harw_session_store::session_part(&ticket.scope.root, &target)? != ticket.scope.part {
            return Err(HostError::Denied(
                crate::index::DENIED_PROJECT_MEMORY.into(),
            ));
        }
        let transcript = store.transcript_path(&target)?;
        let project_meta = meta::meta_path(&ticket.scope.root, &target);
        let project_meta_lock = meta::meta_lock_path(&ticket.scope.root, &target);
        if path_exists(&transcript)? {
            return Err(HostError::Storage(
                "archive destination already exists".into(),
            ));
        }
        let transaction = &destination.transaction;
        let first_user = prefix.first_user_text();
        let seed = prefix.into_seed();
        let count = seed.len();
        let mut journal = Vec::new();
        let mut sequence = 0_u64;
        let mut append = |recorded_at, kind, payload| -> Result<(), HostError> {
            let row = TranscriptRecord::new(
                target.clone(),
                binding.thread.clone(),
                sequence,
                recorded_at,
                kind,
                payload,
            );
            let line = row.to_jsonl_line()?;
            if line.len() > harw_session_store::store::MAX_RECORD_BYTES {
                return Err(HostError::Denied(
                    "archive seed record exceeds limit".into(),
                ));
            }
            journal.extend_from_slice(line.as_bytes());
            sequence += 1;
            Ok(())
        };
        let now = record.created_at;
        append(
            now,
            RecordKind::Lifecycle,
            json!({
                "marker": ARCHIVE_PUBLICATION_MARKER,
                "transaction": transaction,
                "source": ticket.source,
                "source_checkpoint": ticket.revision,
            }),
        )?;
        append(
            now,
            RecordKind::Lifecycle,
            json!({"marker":"history_replace_started","item_count":count}),
        )?;
        for (timestamp, row) in seed {
            append(
                timestamp,
                RecordKind::Item,
                serde_json::to_value(row)
                    .map_err(|_| HostError::Storage("archive seed cannot be encoded".into()))?,
            )?;
        }
        append(
            now,
            RecordKind::Lifecycle,
            json!({"marker":"history_replaced","item_count":count}),
        )?;

        let intent = ArchivePublicationIntent::new(transcript, &journal);
        // A retry under the operation-store lock may remove only its own
        // byte-identical hidden stage. Never touch a published transcript.
        if let Some(staged) = self.host.records.load_archive_intent(&target)? {
            if staged != intent || path_exists(intent.transcript())? {
                return Err(HostError::Storage(
                    "archive staging belongs to another publication".into(),
                ));
            }
            self.host.records.remove_staged_archive_record(&target)?;
            remove_staged_metadata(&project_meta, Some(&project_meta_lock))?;
            self.host.records.remove_archive_intent(&target)?;
        }
        if path_exists(&project_meta)? {
            return Err(HostError::Storage(
                "unowned archive project metadata already exists".into(),
            ));
        }
        // A lock left without a matching intent is not this attempt's file.
        let lock_is_new = !path_exists(&project_meta_lock)?;
        self.host
            .records
            .reserve_archive_publication(&target, &intent)?;
        let mut cleanup = ArchiveStage {
            records: &self.host.records,
            target: &target,
            meta_path: &project_meta,
            created_lock: lock_is_new.then_some(project_meta_lock.as_path()),
            record_staged: false,
            metadata_staged: false,
            preserve_intent: false,
            published: false,
        };
        cleanup.metadata_staged = true;
        meta::update(&ticket.scope.root, &target, |meta| {
            if let Some(project) = &ticket.scope.project {
                meta.cwd = Some(project.project_root.clone());
                meta.project_root = Some(project.project_root.clone());
                meta.project_key = Some(project.project_key.clone());
            }
            meta.title = record.title.clone();
            if meta.title.is_some() {
                meta.title_source = TitleSource::Manual;
            }
            meta.last_origin = Some(LastOrigin::Gateway);
            meta.first_user_message = first_user;
        })?;
        match self.host.records.create_if_absent(&record) {
            Ok(CreateOutcome::Created) => cleanup.record_staged = true,
            Ok(CreateOutcome::Existing(_)) => {
                return Err(HostError::Storage(
                    "archive destination already exists".into(),
                ));
            }
            Err(error) => {
                // Link/persist may have succeeded before directory sync
                // failed. Keep the invisibility gate unless the row is
                // provably absent, and never delete a row found here: it may
                // belong to somebody else.
                let row = self
                    .host
                    .records
                    .root()
                    .join(format!("{}.json", target.as_str()));
                cleanup.preserve_intent = !matches!(path_exists(&row), Ok(false));
                return Err(error);
            }
        }
        self.validate_archive_ticket(ticket)?;
        if !source_fence
            .still_current(&store, &ticket.source)
            .map_err(archive_error)?
        {
            return Err(archive_error(ArchivedForkError::Changed));
        }
        // Readers cannot see the hosted record without the exact journal
        // prefix, nor a legacy profile row before the complete .jsonl is
        // installed. All data and the checked project are synced before that
        // final atomic visibility point. No live core/model is created.
        if let Err(error) =
            harw_session_store::store::persist_noclobber(intent.transcript(), &journal)
        {
            if intent.is_published(&target) {
                cleanup.published = true;
                return Err(HostError::Storage(
                    "archive publication outcome uncertain; do not automatically retry".into(),
                ));
            }
            return Err(error.into());
        }
        cleanup.published = true;
        if let Err(error) = self.host.records.remove_archive_intent(&target) {
            tracing::warn!(%error, "archive committed; could not remove publication intent");
        }
        Ok(self.host.summary(&SlotState::new(
            record,
            self.host.config.arbiter,
            sequence,
            false,
        )))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveDestination {
    id: SessionId,
    transaction: SessionId,
    at: jiff::Timestamp,
}

struct ArchiveStage<'a> {
    records: &'a RecordStore,
    target: &'a SessionId,
    meta_path: &'a Path,
    /// The metadata lock, only when this attempt creates it.
    created_lock: Option<&'a Path>,
    record_staged: bool,
    metadata_staged: bool,
    preserve_intent: bool,
    published: bool,
}

impl Drop for ArchiveStage<'_> {
    fn drop(&mut self) {
        if self.published || self.preserve_intent {
            return;
        }
        if self.record_staged
            && self
                .records
                .remove_staged_archive_record(self.target)
                .is_err()
        {
            // Never unhide a staged record after failed cleanup.
            return;
        }
        if self.metadata_staged
            && remove_staged_metadata(self.meta_path, self.created_lock).is_err()
        {
            // The surviving intent lets a retry finish this cleanup.
            return;
        }
        let _ = self.records.remove_archive_intent(self.target);
    }
}

/// Remove staged metadata and, if owned, its lock, then sync their directory:
/// beside the metadata of a bound target, not always the store root.
fn remove_staged_metadata(meta_path: &Path, lock_path: Option<&Path>) -> std::io::Result<()> {
    for path in std::iter::once(meta_path).chain(lock_path) {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let directory = meta_path.parent().ok_or(std::io::ErrorKind::NotFound)?;
    std::fs::File::open(directory)?.sync_all()
}

fn path_exists(path: &Path) -> Result<bool, HostError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn validate_archive_media(
    driver: &dyn TurnDriver,
    prefix: &ArchivedPrefixV1,
) -> Result<(), HostError> {
    let mut seen = HashSet::new();
    let mut bytes = 0_u64;
    for media in prefix.media_refs() {
        if !seen.insert(media) {
            continue;
        }
        let store = driver
            .archive_media_store()
            .ok_or_else(|| HostError::Denied("archive media store is not available".into()))?;
        bytes = bytes.saturating_add(media.bytes());
        if bytes > MAX_ARCHIVE_MEDIA_BYTES || media.bytes() > store.limits().max_bytes {
            return Err(HostError::Denied(
                "archive media exceeds import limit".into(),
            ));
        }
        if !store.contains(media) {
            return Err(HostError::Denied(
                "archive image is not available in the source store".into(),
            ));
        }
    }
    Ok(())
}

fn archive_error(error: ArchivedForkError) -> HostError {
    match error {
        ArchivedForkError::WrongSource => HostError::NotFound,
        ArchivedForkError::Changed => {
            HostError::Denied("archived revision changed or is no longer retained".into())
        }
        _ => HostError::Denied("archive is not an exact supported retained revision".into()),
    }
}

mod checkpoint_registry;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod continuation_tests {
    use super::*;
    use crate::driver::{ArchiveJournalBinding, CancelSignal, DriverFuture};
    use crate::identity::test_identity::scoped;
    use crate::index::{ProfileIndex, ProfilePage, ProjectPage, ShareSettings};
    use harw_protocol::items::{AssistantMessageItem, ContentPart, TurnItem, UserMessageItem};
    use harw_protocol::media::MediaRef;
    use harw_protocol::session_wire::{ArchivePositionV1, ArchiveRowLocatorV1};
    use harw_types::{ItemId, PermissionTier, ThreadRef};
    use std::ffi::OsString;
    use std::sync::atomic::AtomicUsize;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    const PICTURES: u8 = 60;

    struct PlainIndex(PathBuf);

    impl ProfileIndex for PlainIndex {
        fn sessions_root(&self) -> &Path {
            &self.0
        }
        fn projects(&self, _: &ProjectsParams) -> Result<ProjectPage, HostError> {
            unreachable!("test does not enumerate projects")
        }
        fn page(&self, _: &PageParams) -> Result<ProfilePage, HostError> {
            unreachable!("test does not enumerate profile pages")
        }
        fn row(&self, _: &SessionId) -> Result<Option<ProfileRow>, HostError> {
            Ok(None)
        }
        fn newest(&self, _: usize) -> Result<Vec<ProfileRow>, HostError> {
            Ok(Vec::new())
        }
        fn resolve_project(&self, _: &str) -> Result<Option<ResolvedProject>, HostError> {
            Ok(None)
        }
        fn workdir(&self, _: &SessionId) -> Result<Option<PathBuf>, HostError> {
            Ok(None)
        }
    }

    struct ContinuationDriver {
        sessions: PathBuf,
        records: PathBuf,
        media: harw_media::MediaStore,
        effects: AtomicUsize,
        /// Fail every scope check made while a publication is staged.
        abort: AtomicBool,
    }

    impl ContinuationDriver {
        fn has_intent(&self) -> Result<bool, HostError> {
            Ok(file_names(&self.records)?
                .iter()
                .any(|name| name.to_string_lossy().ends_with(".archive-intent")))
        }
    }

    impl TurnDriver for ContinuationDriver {
        fn supports_archive_checkpoints(&self) -> bool {
            true
        }
        fn archive_published_head(&self, _: &SessionId) -> Result<Option<NonZeroU64>, HostError> {
            Ok(NonZeroU64::new(4))
        }
        fn archive_journal_binding(
            &self,
            session: &SessionId,
        ) -> Result<ArchiveJournalBinding, HostError> {
            if self.abort.load(Ordering::SeqCst) && self.has_intent()? {
                return Err(HostError::Driver("aborted while staged".into()));
            }
            Ok(ArchiveJournalBinding {
                root: self.sessions.clone(),
                thread: thread(session),
            })
        }
        fn archive_media_store(&self) -> Option<&harw_media::MediaStore> {
            Some(&self.media)
        }
        fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
            self.effects.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(HostError::Driver("archive invoked runtime creation".into())) })
        }
        fn run_turn(
            &self,
            _: TurnInput,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            self.effects.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(HostError::Driver("archive invoked model".into())) })
        }
        fn resume_after_approval(
            &self,
            _: &SessionId,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            self.effects.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(HostError::Driver("archive invoked tools".into())) })
        }
        fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
            Box::pin(async { Err(HostError::Driver("archive changed settings".into())) })
        }
        fn model_name(&self, _: &SessionId) -> Option<String> {
            None
        }
    }

    fn thread(session: &SessionId) -> ThreadRef {
        ThreadRef::from_str(format!("test-continuation:{}", session.as_str()))
    }

    /// Names in `dir`; a missing directory holds none.
    fn file_names(dir: &Path) -> std::io::Result<Vec<OsString>> {
        match std::fs::read_dir(dir) {
            Ok(entries) => entries
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    /// Every entry with its bytes; a directory counts by name only.
    fn snapshot(dir: &Path) -> std::io::Result<BTreeMap<OsString, Option<Vec<u8>>>> {
        file_names(dir)?
            .into_iter()
            .map(|name| {
                let path = dir.join(&name);
                let bytes = if path.is_file() {
                    Some(std::fs::read(&path)?)
                } else {
                    None
                };
                Ok((name, bytes))
            })
            .collect()
    }

    /// Distinct one-pixel images, told apart by one palette byte.
    fn pictures(store: &harw_media::MediaStore, count: u8) -> TestResult<Vec<MediaRef>> {
        let mut gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff\x21\xf9\x04\x01\x00\x00\x00\x00\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x01\x44\x00\x3b".to_vec();
        let mut media = Vec::new();
        for n in 0..count {
            gif[13] = n;
            media.push(store.put(&gif)?);
        }
        assert_eq!(
            media.iter().collect::<HashSet<_>>().len(),
            usize::from(count)
        );
        Ok(media)
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        sessions: PathBuf,
        driver: Arc<ContinuationDriver>,
        host: SessionHost,
        conn: HostConnection,
        source: SessionId,
        assistant: ItemId,
    }

    impl Fixture {
        /// An archived source chat whose one user message holds the pictures
        /// that `choose` returns for the driver's own store.
        async fn open(
            limits: harw_media::MediaLimits,
            choose: impl FnOnce(&harw_media::MediaStore) -> TestResult<Vec<MediaRef>>,
        ) -> TestResult<(Self, Vec<MediaRef>)> {
            let temp = tempfile::tempdir()?;
            let sessions = temp.path().join("sessions");
            let state = temp.path().join("host");
            std::fs::create_dir(&sessions)?;
            let driver = Arc::new(ContinuationDriver {
                sessions: sessions.clone(),
                records: RecordStore::new(&state).root().to_path_buf(),
                media: harw_media::MediaStore::open_with(temp.path().join("media"), limits)?,
                effects: AtomicUsize::new(0),
                abort: AtomicBool::new(false),
            });
            let tenant = TenantId::try_from_str("archive-tenant")?;
            let host = SessionHost::open_with_profile(
                HostConfig::new(state),
                driver.clone(),
                Arc::new(crate::DurableTranscripts::open(&sessions)?),
                Arc::new(crate::approvals::MemoryApprovals::new()),
                ToolHost::disabled(),
                ProfileShare {
                    settings: ShareSettings {
                        mode: ShareMode::Continue,
                        tenant: tenant.clone(),
                        legacy_rows: 10,
                        listener_tier: PermissionTier::Operator,
                    },
                    index: Arc::new(PlainIndex(sessions.clone())),
                },
            )?;
            let conn = host.connect(scoped(1, PermissionTier::Operator, &tenant))?;
            let ack = conn
                .hello(HelloParams {
                    client_label: "continuation-fixture".into(),
                    wire_minor: SESSION_WIRE_MINOR,
                    features: vec![features::ARCHIVE_CHECKPOINT_V1.to_owned()],
                    requested_caps: None,
                })
                .await?;
            assert!(
                ack.features
                    .iter()
                    .any(|feature| feature == features::ARCHIVE_CHECKPOINT_V1)
            );

            let source = SessionId::new();
            let record = conn.new_record(source.clone(), Some("source"), None, Some(tenant));
            host.inner.records.save(&record)?;
            let media = choose(&driver.media)?;
            let assistant = ItemId::new();
            let mut content = vec![ContentPart::Text {
                text: "many pictures".into(),
            }];
            content.extend(media.iter().map(|media| ContentPart::Media {
                media: media.clone(),
                detail: None,
            }));
            let at = jiff::Timestamp::from_second(1_700_000_000)?;
            let row = |sequence, kind, payload| {
                TranscriptRecord::new(source.clone(), thread(&source), sequence, at, kind, payload)
            };
            TranscriptStore::new(&sessions).append_group(&[
                row(
                    0,
                    RecordKind::Lifecycle,
                    json!({"marker":"history_replace_started","item_count":2}),
                ),
                row(
                    1,
                    RecordKind::Item,
                    serde_json::to_value(TurnItem::UserMessage(UserMessageItem {
                        files: Vec::new(),
                        file_context: String::new(),
                        id: ItemId::new(),
                        content,
                    }))?,
                ),
                row(
                    2,
                    RecordKind::Item,
                    serde_json::to_value(TurnItem::AssistantMessage(AssistantMessageItem {
                        id: assistant.clone(),
                        content: vec![ContentPart::Text {
                            text: "visible reply".into(),
                        }],
                        phase: None,
                    }))?,
                ),
                row(
                    3,
                    RecordKind::Lifecycle,
                    json!({"marker":"history_replaced","item_count":2}),
                ),
            ])?;
            Ok((
                Self {
                    _temp: temp,
                    sessions,
                    driver,
                    host,
                    conn,
                    source,
                    assistant,
                },
                media,
            ))
        }

        /// Capture the source revision and address its last row.
        async fn request(&self) -> TestResult<ForkInclusiveV1> {
            let generation = self
                .host
                .inner
                .records
                .load(&self.source)?
                .ok_or("source record")?
                .generation;
            let checkpoint = self
                .conn
                .issue_checkpoint_wire(ArchiveCheckpointIssueV1 {
                    session_id: self.source.clone(),
                    expected: ArchivePositionV1 {
                        generation,
                        durable_next: 4,
                    },
                })
                .await?;
            Ok(ForkInclusiveV1 {
                session_id: self.source.clone(),
                checkpoint_id: checkpoint.checkpoint_id,
                row: ArchiveRowLocatorV1 {
                    sequence: 2,
                    item_id: self.assistant.clone(),
                },
                client_operation_id: "continue-many-pictures".into(),
                displayed_prefix: None,
            })
        }

        /// Picture references of the first item in a stored chat, in order.
        fn stored_pictures(&self, session: &SessionId) -> TestResult<Vec<MediaRef>> {
            let rows = TranscriptStore::new(&self.sessions)
                .reader(session)?
                .collect::<Result<Vec<_>, _>>()?;
            let user = rows
                .iter()
                .find(|row| row.kind == RecordKind::Item)
                .ok_or("user row")?;
            let mut media = Vec::new();
            for part in user.payload["content"].as_array().ok_or("user content")? {
                if let Some(reference) = part.get("media") {
                    media.push(serde_json::from_value(reference.clone())?);
                }
            }
            Ok(media)
        }
    }

    #[tokio::test]
    async fn continuing_an_archived_chat_keeps_more_than_fifty_pictures() -> TestResult {
        let (fixture, media) =
            Fixture::open(Default::default(), |store| pictures(store, PICTURES)).await?;
        let store = TranscriptStore::new(&fixture.sessions);
        let source_path = store.transcript_path(&fixture.source)?;
        let before = std::fs::read(&source_path)?;
        let request = fixture.request().await?;

        let continued = fixture.conn.fork_inclusive_wire(request).await?;

        assert_ne!(continued.session_id, fixture.source);
        assert_eq!(fixture.stored_pictures(&continued.session_id)?, media);
        assert_eq!(std::fs::read(&source_path)?, before);
        assert_eq!(fixture.driver.effects.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn aborted_continuation_removes_only_its_own_files_and_can_be_retried() -> TestResult {
        let (fixture, media) =
            Fixture::open(Default::default(), |store| pictures(store, PICTURES)).await?;
        let request = fixture.request().await?;
        let records = &fixture.host.inner.records;
        let files_before = snapshot(&fixture.sessions)?;
        let records_before = records.list()?;

        // The driver refuses only once an intent exists, so this error proves
        // that record, metadata and lock were staged before the abort.
        fixture.driver.abort.store(true, Ordering::SeqCst);
        assert!(matches!(
            fixture.conn.fork_inclusive_wire(request.clone()).await,
            Err(HostError::Driver(_))
        ));
        assert_eq!(snapshot(&fixture.sessions)?, files_before);
        assert!(!fixture.driver.has_intent()?);
        assert_eq!(records.list()?, records_before);

        fixture.driver.abort.store(false, Ordering::SeqCst);
        let continued = fixture.conn.fork_inclusive_wire(request.clone()).await?;
        assert_eq!(fixture.stored_pictures(&continued.session_id)?, media);
        let repeated = fixture.conn.fork_inclusive_wire(request).await?;
        assert_eq!(repeated.session_id, continued.session_id);
        assert_eq!(records.list()?.len(), 2);
        assert_eq!(fixture.driver.effects.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn archived_continuation_keeps_the_byte_limit() -> TestResult {
        // The store itself accepts more, so only the total limit can refuse.
        let limits = harw_media::MediaLimits {
            max_bytes: 32 * 1024 * 1024,
            ..Default::default()
        };
        let (fixture, _) = Fixture::open(limits, |store| {
            let small = pictures(store, 1)?.pop().ok_or("stored picture")?;
            Ok(vec![MediaRef::new(
                *small.digest(),
                small.format(),
                MAX_ARCHIVE_MEDIA_BYTES + 1,
                1,
                1,
            )?])
        })
        .await?;
        let request = fixture.request().await?;
        let records_before = fixture.host.inner.records.list()?;

        assert!(matches!(
            fixture.conn.fork_inclusive_wire(request).await,
            Err(HostError::Denied(reason)) if reason.contains("import limit")
        ));

        assert_eq!(fixture.host.inner.records.list()?, records_before);
        let operations = file_names(&fixture.driver.records.join("archive-forks-v1"))?;
        assert!(
            !operations
                .iter()
                .any(|name| name.to_string_lossy().ends_with(".json"))
        );
        Ok(())
    }
}
