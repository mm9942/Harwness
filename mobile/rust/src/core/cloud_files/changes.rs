//! Browsing, reading and changing files over the sealed frames of Cloud Files v2.
//!
//! A source of [`MobileTransfers::cloud_file_source`](super::MobileTransfers::cloud_file_source)
//! has the keys for this. Any other source, and any host that only offers v1, answers
//! [`CloudBrowseError::Unsupported`] here and is read with the v1 methods.
//!
//! `name` and `path` are exact and belong into requests. `label` and `excerpt` are only for
//! display.

use std::future::Future;
use std::sync::Arc;

use harw_protocol::cloud_files::EntryKind;
use harw_protocol::cloud_files_v2::{
    Change, ChangeOp, ChangeResult, Expected, FileOrigin, FileRow, TextChange,
};
use harw_sealed_files::change::{self, MAX_TEXT_FILE};
use harw_sealed_files::client::{HostClient, TextPiece};
use harw_sealed_files::store::WrapError;
use harw_types::ContentDigest;
use tokio_util::task::AbortOnDropHandle;

use super::{
    CALL_DEADLINE, CloudBrowseError, FileCarrier, MobileFileSource, Result, plain_absolute_path,
    scoped,
};

/// One file or folder below an export.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileFilePath {
    pub export: String,
    /// Relative to the export.
    pub path: String,
}

#[derive(uniffi::Record)]
pub struct MobileHostExport {
    pub id: String,
    pub label: String,
    pub absolute_path: Option<String>,
    pub writable: bool,
    /// Whether the person may be asked to allow writing. The host decides again.
    pub may_allow_writing: bool,
}

#[derive(uniffi::Record)]
pub struct MobilePathEntry {
    /// The exact name if `addressable`, and otherwise nothing to build a path from.
    pub name: String,
    pub label: String,
    pub addressable: bool,
    pub directory: bool,
    pub size: Option<u64>,
    pub revision: String,
}

#[derive(uniffi::Record)]
pub struct MobilePathPage {
    pub entries: Vec<MobilePathEntry>,
    pub next_cursor: Option<String>,
    /// The host withheld names.
    pub left_out: bool,
}

#[derive(uniffi::Record)]
pub struct MobileFileText {
    pub revision: String,
    pub digest: Vec<u8>,
    pub text: String,
}

#[derive(uniffi::Record)]
pub struct MobileFileMatch {
    pub path: String,
    pub label: String,
    pub directory: bool,
    pub size: Option<u64>,
    pub revision: String,
    pub line: Option<u64>,
    pub excerpt: Option<String>,
}

#[derive(uniffi::Record)]
pub struct MobileFileSearch {
    pub matches: Vec<MobileFileMatch>,
    pub complete: bool,
    pub left_out: bool,
}

#[derive(uniffi::Record)]
pub struct MobileTextPreview {
    pub diff: String,
    /// Lines of the whole change, also when `diff` is shortened.
    pub added: u64,
    pub removed: u64,
    pub shortened: bool,
}

#[derive(Clone, uniffi::Enum)]
pub enum MobileTextChange {
    Exact {
        old: String,
        new: String,
        replace_all: bool,
    },
    /// A unified patch that must fit exactly.
    Patch {
        text: String,
    },
    Full {
        text: String,
    },
}

#[derive(uniffi::Enum)]
pub enum MobileTextRebase {
    Merged {
        text: String,
    },
    Conflicts {
        count: u64,
        /// 1-based line of the common base.
        first_line: u64,
    },
}

/// The state a change was made for. In any other state the host refuses it.
#[derive(Clone, uniffi::Enum)]
pub enum MobileExpectedFile {
    Absent,
    Revision {
        revision: String,
        /// The 32 bytes of [`MobileFileText::digest`] if the content was read.
        digest: Option<Vec<u8>>,
    },
}

#[derive(Clone, uniffi::Enum)]
pub enum MobileFileOperation {
    CreateFile {
        text: String,
    },
    CreateFolder,
    EditText {
        change: MobileTextChange,
    },
    Rename {
        name: String,
    },
    /// The complete new path in the same export.
    Move {
        to: String,
    },
    Delete {
        permanent: bool,
        /// The person has seen the number of [`CloudBrowseError::HiddenContent`].
        include_hidden: bool,
    },
}

#[derive(Clone, uniffi::Record)]
pub struct MobileFileChange {
    /// From [`MobileFileSource::new_change_id`]. The same ID always belongs to the same change.
    pub change_id: String,
    pub target: MobileFilePath,
    pub expected: MobileExpectedFile,
    pub operation: MobileFileOperation,
}

/// `target` and `revision` are absent after a deletion. A target without a revision means that
/// the change was made and the file has to be read again.
#[derive(uniffi::Record)]
pub struct MobileFileChangeResult {
    pub change_id: String,
    pub target: Option<MobileFilePath>,
    pub revision: Option<String>,
    pub digest: Option<Vec<u8>>,
    pub trash_id: Option<String>,
}

#[derive(Clone, uniffi::Record)]
pub struct MobileTrashEntry {
    pub trash_id: String,
    pub origin: MobileFilePath,
    pub directory: bool,
    pub size: Option<u64>,
    pub revision: String,
    pub deleted_at_ms: u64,
}

#[derive(uniffi::Record)]
pub struct MobileTrashPage {
    pub entries: Vec<MobileTrashEntry>,
    pub next_cursor: Option<String>,
}

#[derive(uniffi::Record)]
pub struct MobileFolderFile {
    pub path: String,
    pub size: Option<u64>,
    pub revision: String,
}

/// Everything below a folder. All paths are relative to the export.
#[derive(uniffi::Record)]
pub struct MobileFolderFiles {
    /// Parents come before their children. The folder itself is not included.
    pub folders: Vec<String>,
    pub files: Vec<MobileFolderFile>,
    pub left_out: bool,
    /// Entries whose names cannot be part of a path.
    pub unreachable: u64,
}

impl From<MobileFilePath> for FileOrigin {
    fn from(path: MobileFilePath) -> Self {
        Self {
            export: path.export,
            path: path.path,
        }
    }
}

impl From<FileOrigin> for MobileFilePath {
    fn from(origin: FileOrigin) -> Self {
        Self {
            export: origin.export,
            path: origin.path,
        }
    }
}

impl From<FileRow> for MobilePathEntry {
    fn from(row: FileRow) -> Self {
        Self {
            label: shown(&row.name),
            name: row.name,
            addressable: row.addressable,
            directory: row.kind == EntryKind::Directory,
            size: row.size,
            revision: row.revision,
        }
    }
}

impl From<ChangeResult> for MobileFileChangeResult {
    fn from(result: ChangeResult) -> Self {
        Self {
            change_id: result.change_id,
            target: result.origin.map(Into::into),
            revision: result.revision,
            digest: result.digest.map(Vec::from),
            trash_id: result.trash_id,
        }
    }
}

impl From<TextChange> for MobileTextChange {
    fn from(change: TextChange) -> Self {
        match change {
            TextChange::Exact {
                old,
                new,
                replace_all,
            } => Self::Exact {
                old,
                new,
                replace_all,
            },
            TextChange::Patch { text } => Self::Patch { text },
            TextChange::Full { text } => Self::Full { text },
        }
    }
}

impl From<MobileTextChange> for TextChange {
    fn from(change: MobileTextChange) -> Self {
        match change {
            MobileTextChange::Exact {
                old,
                new,
                replace_all,
            } => Self::Exact {
                old,
                new,
                replace_all,
            },
            MobileTextChange::Patch { text } => Self::Patch { text },
            MobileTextChange::Full { text } => Self::Full { text },
        }
    }
}

/// Makes characters visible that could show a name in another order.
fn shown(value: &str) -> String {
    value.replace(
        |c: char| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'),
        "\u{fffd}",
    )
}

/// Anything but 32 bytes is refused before something is sent.
pub(super) fn exact_digest(digest: Option<Vec<u8>>) -> Result<Option<[u8; 32]>> {
    digest
        .map(|digest| digest.try_into().map_err(|_| CloudBrowseError::Invalid))
        .transpose()
}

fn wire_change(change: MobileFileChange) -> Result<Change> {
    Ok(Change {
        change_id: change.change_id,
        origin: change.target.into(),
        expected: match change.expected {
            MobileExpectedFile::Absent => Expected::Absent,
            MobileExpectedFile::Revision { revision, digest } => Expected::Revision {
                revision,
                digest: exact_digest(digest)?,
            },
        },
        op: match change.operation {
            MobileFileOperation::CreateFile { text } => ChangeOp::CreateFile { text },
            MobileFileOperation::CreateFolder => ChangeOp::CreateFolder,
            MobileFileOperation::EditText { change } => ChangeOp::EditText(change.into()),
            MobileFileOperation::Rename { name } => ChangeOp::Rename { name },
            MobileFileOperation::Move { to } => ChangeOp::Move { to },
            MobileFileOperation::Delete {
                permanent,
                include_hidden,
            } => ChangeOp::Delete {
                permanent,
                include_hidden,
            },
        },
    })
}

fn wire_restore(change_id: String, entry: MobileTrashEntry, to: Option<String>) -> Change {
    Change {
        change_id,
        origin: FileOrigin {
            export: entry.origin.export,
            path: to.unwrap_or(entry.origin.path),
        },
        expected: Expected::Absent,
        op: ChangeOp::Restore {
            trash_id: entry.trash_id,
        },
    }
}

fn wire_purge(change_id: String, entry: MobileTrashEntry) -> Change {
    Change {
        change_id,
        origin: entry.origin.into(),
        expected: Expected::Revision {
            revision: entry.revision,
            digest: None,
        },
        op: ChangeOp::Purge {
            trash_id: entry.trash_id,
        },
    }
}

fn wire_empty_trash(change_id: String, newest: MobileTrashEntry, count: u64) -> Change {
    Change {
        change_id,
        origin: newest.origin.into(),
        expected: Expected::Revision {
            revision: newest.revision,
            digest: None,
        },
        op: ChangeOp::EmptyTrash {
            trash_id: newest.trash_id,
            count,
        },
    }
}

fn check_texts(texts: &[&str]) -> Result<()> {
    if texts.iter().any(|text| text.len() > MAX_TEXT_FILE) {
        return Err(CloudBrowseError::TooLarge);
    }
    Ok(())
}

/// Joins the pieces of one text. All of them must belong to the same state of the file.
#[derive(Default)]
struct WholeText {
    /// Revision, digest and size.
    state: Option<(String, [u8; 32], u64)>,
    text: String,
}

impl WholeText {
    fn next(&self) -> u64 {
        self.text.len() as u64
    }

    /// Returns whether the text is complete.
    fn accept(&mut self, piece: TextPiece) -> Result<bool> {
        if piece.size > MAX_TEXT_FILE as u64 {
            return Err(CloudBrowseError::TooLarge);
        }
        let state = (piece.revision, piece.digest, piece.size);
        if *self.state.get_or_insert_with(|| state.clone()) != state {
            return Err(CloudBrowseError::Changed);
        }
        if piece.offset != self.next() {
            return Err(CloudBrowseError::Transfer);
        }
        self.text.push_str(&piece.text);
        if self.next() == piece.size {
            return Ok(true);
        }
        if piece.text.is_empty() || self.next() > piece.size {
            return Err(CloudBrowseError::Transfer);
        }
        Ok(false)
    }

    fn finish(self) -> Result<MobileFileText> {
        let (revision, digest, _) = self.state.ok_or(CloudBrowseError::Transfer)?;
        if *ContentDigest::of(self.text.as_bytes()).as_bytes() != digest {
            return Err(CloudBrowseError::Transfer);
        }
        Ok(MobileFileText {
            revision,
            digest: digest.to_vec(),
            text: self.text,
        })
    }
}

impl MobileFileSource {
    async fn client(&self) -> Result<Arc<HostClient>> {
        self.client
            .get_or_try_init(|| self.new_client())
            .await
            .cloned()
    }

    /// Runs inside the runtime. Reading the keys may take a moment.
    async fn new_client(&self) -> Result<Arc<HostClient>> {
        let home = self.home.clone().ok_or(CloudBrowseError::Unsupported)?;
        let (host, own) = (self.route.host_end()?, self.route.client_end()?);
        let opening = home.clone();
        let keys = tokio::task::spawn_blocking(move || opening.open_keys(true))
            .await
            .map_err(|_| CloudBrowseError::Transfer)?
            .map_err(|error| match error {
                WrapError::Locked => CloudBrowseError::Locked,
                WrapError::Lost | WrapError::Failed => CloudBrowseError::Transfer,
            })?;
        let known = home.known_host(host.clone(), own);
        let carrier = Arc::new(FileCarrier::browsing(self, host, home));
        Ok(Arc::new(HostClient::new(carrier, keys.files(), known)))
    }

    /// Requests of the client have their own time limits. `stopped` is the answer if the
    /// visit ends after the start.
    async fn on_client<T, W>(
        self: &Arc<Self>,
        stopped: CloudBrowseError,
        call: impl FnOnce(Arc<HostClient>) -> W + Send + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
        W: Future<Output = Result<T>> + Send + 'static,
    {
        if self.stop.is_cancelled() {
            return Err(CloudBrowseError::Cancelled);
        }
        let source = self.clone();
        let task = self.runtime.spawn(async move {
            let work = async { call(source.client().await?).await };
            let result = tokio::select! { biased;
                () = source.stop.cancelled() => Err(stopped),
                result = work => result,
            };
            match result {
                // The end of the visit itself broke the connection.
                Err(CloudBrowseError::Offline) if source.stop.is_cancelled() => Err(stopped),
                result => result,
            }
        });
        AbortOnDropHandle::new(task).await.unwrap_or(Err(stopped))
    }

    async fn on_host<T, W>(
        self: &Arc<Self>,
        call: impl FnOnce(Arc<HostClient>) -> W + Send + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
        W: Future<Output = Result<T>> + Send + 'static,
    {
        self.on_client(CloudBrowseError::Cancelled, call).await
    }

    /// The client asks for the outcome by itself. What stays open is never reported as failed.
    async fn send_change(self: &Arc<Self>, change: Change) -> Result<MobileFileChangeResult> {
        self.on_client(CloudBrowseError::Unanswered, move |client| async move {
            Ok(client.change(&change).await?.into())
        })
        .await
    }
}

#[uniffi::export]
impl MobileFileSource {
    /// Whether this source and its host offer the methods of Cloud Files v2.
    pub async fn supports_changes(self: Arc<Self>) -> Result<bool> {
        if self.home.is_none() {
            return Ok(false);
        }
        let source = self.clone();
        scoped(
            &self.runtime,
            self.stop.clone(),
            CALL_DEADLINE,
            async move { Ok(source.connected().await?.connection().cloud_files_v2()) },
        )
        .await
    }

    pub async fn exports_v2(self: Arc<Self>) -> Result<Vec<MobileHostExport>> {
        self.on_host(move |client| async move {
            let exports = client.exports().await?;
            Ok(exports
                .into_iter()
                .map(|export| MobileHostExport {
                    id: export.id,
                    label: shown(&export.label),
                    absolute_path: export
                        .absolute_path
                        .filter(|path| plain_absolute_path(path)),
                    writable: export.writable,
                    may_allow_writing: export.may_allow_writing,
                })
                .collect())
        })
        .await
    }

    /// One page of a folder. No path means the root of the export. After
    /// [`CloudBrowseError::Reload`] the folder is loaded again from the start.
    pub async fn list_path(
        self: Arc<Self>,
        export: String,
        path: Option<String>,
        after: Option<String>,
    ) -> Result<MobilePathPage> {
        self.on_host(move |client| async move {
            let page = client
                .list(&export, path.as_deref(), after.as_deref())
                .await?;
            Ok(MobilePathPage {
                entries: page.entries.into_iter().map(Into::into).collect(),
                next_cursor: page.next,
                left_out: page.left_out,
            })
        })
        .await
    }

    pub async fn stat(self: Arc<Self>, target: MobileFilePath) -> Result<MobilePathEntry> {
        self.on_host(move |client| async move { Ok(client.stat(&target.into()).await?.into()) })
            .await
    }

    /// Reads a whole text of at most 8 MiB. A larger one is
    /// [`CloudBrowseError::TooLarge`] and needs a download.
    pub async fn read_text(self: Arc<Self>, target: MobileFilePath) -> Result<MobileFileText> {
        self.on_host(move |client| async move {
            let origin = FileOrigin::from(target);
            let mut whole = WholeText::default();
            loop {
                let piece = client.read_text(&origin, whole.next()).await?;
                if whole.accept(piece)? {
                    return whole.finish();
                }
            }
        })
        .await
    }

    /// Searches names, text or both within an export or one of its folders.
    pub async fn search(
        self: Arc<Self>,
        export: String,
        path: Option<String>,
        name: Option<String>,
        text: Option<String>,
    ) -> Result<MobileFileSearch> {
        self.on_host(move |client| async move {
            let found = client
                .search(&export, path.as_deref(), name.as_deref(), text.as_deref())
                .await?;
            Ok(MobileFileSearch {
                matches: found
                    .matches
                    .into_iter()
                    .map(|found| MobileFileMatch {
                        label: shown(&found.path),
                        path: found.path,
                        directory: found.kind == EntryKind::Directory,
                        size: found.size,
                        revision: found.revision,
                        line: found.line,
                        excerpt: found.excerpt.as_deref().map(shown),
                    })
                    .collect(),
                complete: found.complete,
                left_out: found.left_out,
            })
        })
        .await
    }

    pub async fn trash(
        self: Arc<Self>,
        export: String,
        after: Option<String>,
    ) -> Result<MobileTrashPage> {
        self.on_host(move |client| async move {
            let page = client.trash(&export, after.as_deref()).await?;
            Ok(MobileTrashPage {
                entries: page
                    .entries
                    .into_iter()
                    .map(|entry| MobileTrashEntry {
                        trash_id: entry.trash_id,
                        origin: entry.origin.into(),
                        directory: entry.kind == EntryKind::Directory,
                        size: entry.size,
                        revision: entry.revision,
                        deleted_at_ms: entry.deleted_at_ms,
                    })
                    .collect(),
                next_cursor: page.next,
            })
        })
        .await
    }

    /// Everything below a folder, to queue its transfer. More than 10 000 entries or 64 levels
    /// are [`CloudBrowseError::TooLarge`].
    pub async fn folder_files(
        self: Arc<Self>,
        target: MobileFilePath,
    ) -> Result<MobileFolderFiles> {
        self.on_host(move |client| async move {
            let listing = client.folder_files(&target.into()).await?;
            Ok(MobileFolderFiles {
                folders: listing.folders,
                files: listing
                    .files
                    .into_iter()
                    .map(|file| MobileFolderFile {
                        path: file.path,
                        size: file.size,
                        revision: file.revision,
                    })
                    .collect(),
                left_out: listing.left_out,
                unreachable: listing.unreachable,
            })
        })
        .await
    }

    /// Makes one change. After [`CloudBrowseError::Unanswered`] only the identical change with
    /// the same ID may be sent again. After [`CloudBrowseError::OutcomeUnknown`] only the
    /// current state may be read.
    pub async fn change(
        self: Arc<Self>,
        change: MobileFileChange,
    ) -> Result<MobileFileChangeResult> {
        self.send_change(wire_change(change)?).await
    }

    /// Brings an entry of the trash back, to its old path or to `to`. It never replaces
    /// anything. The outcome is as with [`Self::change`].
    pub async fn restore(
        self: Arc<Self>,
        change_id: String,
        entry: MobileTrashEntry,
        to: Option<String>,
    ) -> Result<MobileFileChangeResult> {
        self.send_change(wire_restore(change_id, entry, to)).await
    }

    /// Deletes an entry of the trash for good. The outcome is as with [`Self::change`].
    pub async fn purge(
        self: Arc<Self>,
        change_id: String,
        entry: MobileTrashEntry,
    ) -> Result<MobileFileChangeResult> {
        self.send_change(wire_purge(change_id, entry)).await
    }

    /// Deletes `newest` and every older entry of its export's trash for good. `count` is the
    /// number of entries that the person confirmed. If the trash holds another number of them
    /// the host answers [`CloudBrowseError::Changed`] and removes nothing. The outcome is as
    /// with [`Self::change`].
    pub async fn empty_trash(
        self: Arc<Self>,
        change_id: String,
        newest: MobileTrashEntry,
        count: u64,
    ) -> Result<MobileFileChangeResult> {
        self.send_change(wire_empty_trash(change_id, newest, count))
            .await
    }

    /// Allows this device to write in an export. Only for a person's own confirmation in the
    /// user interface, never registered as a tool. It is sent once: after
    /// [`CloudBrowseError::Unanswered`] read [`Self::exports_v2`] again.
    pub async fn allow_writing(self: Arc<Self>, export: String) -> Result<()> {
        self.on_client(CloudBrowseError::Unanswered, move |client| async move {
            Ok(client.allow_writing(&export).await?)
        })
        .await
    }

    /// A new random ID. The user interface stores it with the draft before the change is sent.
    pub fn new_change_id(&self) -> Result<String> {
        let mut id = [0_u8; 16];
        aws_lc_rs::rand::fill(&mut id).map_err(|_| CloudBrowseError::Transfer)?;
        Ok(hex::encode(id))
    }

    /// What a change does, for display. Blocks; call off the main thread.
    pub fn preview_change(&self, old: String, new: String) -> Result<MobileTextPreview> {
        check_texts(&[&old, &new])?;
        let preview = change::preview(&old, &new);
        Ok(MobileTextPreview {
            diff: preview.diff,
            added: preview.added,
            removed: preview.removed,
            shortened: preview.shortened,
        })
    }

    /// The smallest form of a change. [`CloudBrowseError::TooLarge`] means that the new text
    /// has to be uploaded, with the same expectation. Blocks; call off the main thread.
    pub fn smallest_change(&self, old: String, new: String) -> Result<MobileTextChange> {
        check_texts(&[&old, &new])?;
        let change = change::smallest_change(&old, &new);
        if !change.is_valid() {
            return Err(CloudBrowseError::TooLarge);
        }
        Ok(change.into())
    }

    /// Applies my change of `base` to `theirs`. Blocks; call off the main thread.
    pub fn rebase_change(
        &self,
        base: String,
        mine: String,
        theirs: String,
    ) -> Result<MobileTextRebase> {
        check_texts(&[&base, &mine, &theirs])?;
        match change::rebase(&base, &mine, &theirs) {
            Ok(text) => Ok(MobileTextRebase::Merged {
                text: String::from_utf8(text).map_err(|_| CloudBrowseError::Transfer)?,
            }),
            Err(conflicts) => Ok(MobileTextRebase::Conflicts {
                count: conflicts.count as u64,
                first_line: conflicts.first_line,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::cloud_files_v2::MAX_INLINE_TEXT;
    use harw_protocol::e2ee::credential::MESSAGE_PUBLIC_KEY_BYTES;
    use harw_sealed_files::client::{
        CarrierError, CarrierFuture, FrameCarrier, FrameLane, KnownHost, Lane,
    };
    use harw_sealed_files::keys::{FileKeys, FileRoute};
    use tokio::sync::Notify;

    use super::super::tests::host_profile;
    use super::*;
    use crate::MobileCore;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    /// Connections to a host without v2, or attempts that never end.
    struct FakeCarrier {
        dialing: Option<Arc<Notify>>,
    }

    impl FrameCarrier for FakeCarrier {
        fn lane(&self, _lane: Lane) -> CarrierFuture<'_, Arc<dyn FrameLane>> {
            Box::pin(async move {
                if let Some(dialing) = &self.dialing {
                    dialing.notify_one();
                    std::future::pending::<()>().await;
                }
                Err(CarrierError::Unsupported)
            })
        }

        fn learned(&self, _tenant: &str, _issuer: &[u8; MESSAGE_PUBLIC_KEY_BYTES]) {}

        fn retire(&self) {}
    }

    fn source() -> TestResult<(Arc<MobileCore>, Arc<MobileFileSource>)> {
        let core = MobileCore::new(vec![3; 32], "Phone".into())?;
        let source = core.cloud_file_source(host_profile(false)?, host_profile(false)?)?;
        Ok((core, source))
    }

    fn connect(source: &MobileFileSource, dialing: Option<Arc<Notify>>) -> TestResult {
        let known = KnownHost {
            route: FileRoute {
                host: source.route.host_end()?,
                client: source.route.client_end()?,
                tenant: None,
            },
            issuer: None,
        };
        let keys = Arc::new(FileKeys::generate()?);
        let client = HostClient::new(Arc::new(FakeCarrier { dialing }), keys, known);
        source
            .client
            .set(Arc::new(client))
            .map_err(|_| "the source already has a client")?;
        Ok(())
    }

    fn target(path: &str) -> MobileFilePath {
        MobileFilePath {
            export: "home".into(),
            path: path.into(),
        }
    }

    fn folder(change_id: &str) -> MobileFileChange {
        MobileFileChange {
            change_id: change_id.into(),
            target: target("docs/new"),
            expected: MobileExpectedFile::Absent,
            operation: MobileFileOperation::CreateFolder,
        }
    }

    fn trash_entry() -> MobileTrashEntry {
        MobileTrashEntry {
            trash_id: "t-1".into(),
            origin: target("docs/a.txt"),
            directory: false,
            size: None,
            revision: "r-1".into(),
            deleted_at_ms: 1,
        }
    }

    #[tokio::test]
    async fn a_source_without_keys_only_reads() -> TestResult {
        let (_core, source) = source()?;
        assert!(!source.clone().supports_changes().await?);
        assert_eq!(
            source.clone().exports_v2().await.err(),
            Some(CloudBrowseError::Unsupported)
        );
        assert_eq!(
            source.change(folder("c-1")).await.err(),
            Some(CloudBrowseError::Unsupported)
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_host_with_only_v1_does_not_support_changes() -> TestResult {
        let (_core, source) = source()?;
        connect(&source, None)?;
        assert_eq!(
            source.clone().change(folder("c-1")).await.err(),
            Some(CloudBrowseError::Unsupported)
        );
        assert_eq!(
            source.allow_writing("home".into()).await.err(),
            Some(CloudBrowseError::Unsupported)
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_stopped_change_is_never_reported_as_failed() -> TestResult {
        let (_core, source) = source()?;
        let dialing = Arc::new(Notify::new());
        connect(&source, Some(dialing.clone()))?;
        let (changed, listed, ()) = tokio::join!(
            source.clone().change(folder("c-1")),
            source.clone().list_path("home".into(), None, None),
            async {
                dialing.notified().await;
                source.invalidate();
            },
        );
        assert_eq!(changed.err(), Some(CloudBrowseError::Unanswered));
        assert_eq!(listed.err(), Some(CloudBrowseError::Cancelled));
        // Nothing starts after the end of the visit.
        assert_eq!(
            source.change(folder("c-2")).await.err(),
            Some(CloudBrowseError::Cancelled)
        );
        Ok(())
    }

    #[test]
    fn every_operation_becomes_a_valid_change() -> TestResult {
        let revision = || MobileExpectedFile::Revision {
            revision: "r-1".into(),
            digest: Some(vec![7; 32]),
        };
        let expected = Expected::Revision {
            revision: "r-1".into(),
            digest: Some([7; 32]),
        };
        for (absent, operation, op) in [
            (
                true,
                MobileFileOperation::CreateFile { text: "a".into() },
                ChangeOp::CreateFile { text: "a".into() },
            ),
            (
                true,
                MobileFileOperation::CreateFolder,
                ChangeOp::CreateFolder,
            ),
            (
                false,
                MobileFileOperation::EditText {
                    change: MobileTextChange::Exact {
                        old: "a".into(),
                        new: "b".into(),
                        replace_all: true,
                    },
                },
                ChangeOp::EditText(TextChange::Exact {
                    old: "a".into(),
                    new: "b".into(),
                    replace_all: true,
                }),
            ),
            (
                false,
                MobileFileOperation::Rename { name: "b".into() },
                ChangeOp::Rename { name: "b".into() },
            ),
            (
                false,
                MobileFileOperation::Move { to: "b/c".into() },
                ChangeOp::Move { to: "b/c".into() },
            ),
            (
                false,
                MobileFileOperation::Delete {
                    permanent: true,
                    include_hidden: false,
                },
                ChangeOp::Delete {
                    permanent: true,
                    include_hidden: false,
                },
            ),
        ] {
            let change = wire_change(MobileFileChange {
                change_id: "c-1".into(),
                target: target("docs/a.txt"),
                expected: if absent {
                    MobileExpectedFile::Absent
                } else {
                    revision()
                },
                operation,
            })?;
            assert!(change.is_valid());
            assert_eq!(change.change_id, "c-1");
            assert_eq!(change.origin.path, "docs/a.txt");
            assert!(change.op == op);
            assert!(
                change.expected
                    == if absent {
                        Expected::Absent
                    } else {
                        expected.clone()
                    }
            );
        }
        Ok(())
    }

    #[test]
    fn restoring_expects_a_free_name_and_purging_the_shown_entry() {
        let back = wire_restore("c-1".into(), trash_entry(), None);
        assert!(back.is_valid() && back.expected == Expected::Absent);
        assert_eq!(back.origin.path, "docs/a.txt");
        let other = wire_restore("c-1".into(), trash_entry(), Some("docs/b.txt".into()));
        assert_eq!(other.origin.path, "docs/b.txt");
        assert_eq!(other.origin.export, "home");
        let purge = wire_purge("c-2".into(), trash_entry());
        assert!(purge.is_valid());
        assert!(
            purge.expected
                == Expected::Revision {
                    revision: "r-1".into(),
                    digest: None,
                }
        );
        assert!(
            purge.op
                == ChangeOp::Purge {
                    trash_id: "t-1".into()
                }
        );
    }

    #[test]
    fn emptying_the_trash_names_the_newest_entry_and_the_shown_number() {
        let empty = wire_empty_trash("c-1".into(), trash_entry(), 70);
        assert!(empty.is_valid());
        assert_eq!(empty.origin.path, "docs/a.txt");
        assert!(
            empty.expected
                == Expected::Revision {
                    revision: "r-1".into(),
                    digest: None,
                }
        );
        assert!(
            empty.op
                == ChangeOp::EmptyTrash {
                    trash_id: "t-1".into(),
                    count: 70,
                }
        );
        assert!(!wire_empty_trash("c-1".into(), trash_entry(), 0).is_valid());
    }

    #[test]
    fn a_digest_of_another_length_is_refused() {
        for length in [0, 31, 33] {
            assert!(exact_digest(Some(vec![1; length])) == Err(CloudBrowseError::Invalid));
        }
        assert!(exact_digest(Some(vec![1; 32])) == Ok(Some([1; 32])));
        assert!(exact_digest(None) == Ok(None));
    }

    #[test]
    fn labels_show_what_could_reorder_them_and_names_stay_exact() {
        let row = FileRow {
            name: "a\u{202e}fdp.exe\u{2069}".into(),
            addressable: true,
            kind: EntryKind::File,
            size: None,
            revision: "r-1".into(),
        };
        let entry = MobilePathEntry::from(row);
        assert_eq!(entry.name, "a\u{202e}fdp.exe\u{2069}");
        assert_eq!(entry.label, "a\u{fffd}fdp.exe\u{fffd}");
        assert!(entry.size.is_none());
    }

    #[test]
    fn a_text_is_joined_only_from_one_state_of_the_file() -> TestResult {
        let piece = |revision: &str, offset: u64, text: &str| TextPiece {
            revision: revision.into(),
            digest: *ContentDigest::of(b"abcd").as_bytes(),
            size: 4,
            offset,
            text: text.into(),
        };
        let mut whole = WholeText::default();
        assert!(!whole.accept(piece("r-1", 0, "ab"))?);
        assert!(whole.accept(piece("r-1", 2, "cd"))?);
        assert_eq!(whole.finish()?.text, "abcd");

        let mut whole = WholeText::default();
        whole.accept(piece("r-1", 0, "ab"))?;
        assert!(whole.accept(piece("r-2", 2, "cd")) == Err(CloudBrowseError::Changed));
        assert!(whole.accept(piece("r-1", 2, "")) == Err(CloudBrowseError::Transfer));
        assert!(whole.accept(piece("r-1", 2, "cde")) == Err(CloudBrowseError::Transfer));

        let mut whole = WholeText::default();
        whole.accept(piece("r-1", 0, "abce"))?;
        assert!(whole.finish().err() == Some(CloudBrowseError::Transfer));

        let mut large = piece("r-1", 0, "ab");
        large.size = MAX_TEXT_FILE as u64 + 1;
        assert!(WholeText::default().accept(large) == Err(CloudBrowseError::TooLarge));
        Ok(())
    }

    #[test]
    fn text_functions_report_limits_and_conflicts() -> TestResult {
        let (_core, source) = source()?;
        let id = source.new_change_id()?;
        assert!(id.len() == 32 && id != source.new_change_id()?);

        let small = source.smallest_change("a\nb\n".into(), "a\nc\n".into())?;
        assert!(TextChange::from(small).is_valid());
        let large = "x".repeat(MAX_INLINE_TEXT + 1);
        assert_eq!(
            source.smallest_change(String::new(), large).err(),
            Some(CloudBrowseError::TooLarge)
        );
        let huge = "x".repeat(MAX_TEXT_FILE + 1);
        assert_eq!(
            source.preview_change(String::new(), huge).err(),
            Some(CloudBrowseError::TooLarge)
        );

        let preview = source.preview_change("a\n".into(), "b\n".into())?;
        assert_eq!((preview.added, preview.removed), (1, 1));
        let rebase = source.rebase_change("a\nb\n".into(), "a\nc\n".into(), "a\nd\n".into())?;
        assert!(matches!(
            rebase,
            MobileTextRebase::Conflicts {
                count: 1,
                first_line: 2
            }
        ));
        Ok(())
    }
}
