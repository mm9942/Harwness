//! An isolated, read-only Cloud Files browse visit over a pinned Onion route,
//! and the sealed visit for changes, transfers and commands beside it.

use std::{collections::HashSet, fmt, future::Future, sync::Arc, time::Duration};

use harw_protocol::{
    ClientCaps, PortError, SessionPort,
    cloud_files::{self as wire, ChunkRequest, EntryKind, FilesCommand, FilesReply},
    session_wire::features,
};
#[cfg(feature = "cloud-files-shared-carrier")]
use harw_session_remote::OnionConnector;
use harw_session_remote::{ConnectCancellation, ConnectOptions, RemotePort};
use tokio::sync::Mutex;

use crate::{ConnectionProfile, NodeContext, RemoteSource};

#[cfg(unix)]
mod sealed;
mod transfer;
#[cfg(unix)]
#[doc(hidden)]
pub use sealed::SealedFilesRetire;
#[cfg(unix)]
pub use sealed::{SealedFilesHome, SealedFilesVisit};
pub use transfer::CloudFileBlock;
use transfer::Transfer;

/// The maximum supported desktop download, in bytes.
pub const MAX_CLOUD_FILE_BYTES: u64 = 256 * 1024 * 1024;
const RPC_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_EXPORTS: usize = 128;
const MAX_PAGE: usize = 64;

type Result<T> = std::result::Result<T, CloudFilesError>;

#[derive(Clone)]
enum Carrier {
    Context(NodeContext),
    #[cfg(feature = "cloud-files-shared-carrier")]
    Pinned(OnionConnector),
    Managed(Arc<harw_session_remote::rollover::MountedRollover>),
}

/// A reviewed profile using a pinned, independently admitted Files connection.
pub struct CloudFilesClient {
    profile: ConnectionProfile,
    carrier: Carrier,
    /// Only sealed visits need it: they are bound to both ends.
    #[cfg(unix)]
    own: Option<harw_node_transport::NodeIdentity>,
    #[cfg(unix)]
    admitted: Option<sealed::Admission>,
}

impl CloudFilesClient {
    pub(crate) fn new(profile: ConnectionProfile, context: NodeContext) -> Self {
        Self {
            profile,
            #[cfg(unix)]
            own: Some(context.rollover_identity().clone()),
            carrier: Carrier::Context(context),
            #[cfg(unix)]
            admitted: None,
        }
    }

    /// Internal desktop composition using the actual pinned enrollment connector.
    /// No socket or generic SessionPort is exposed by this client.
    #[cfg(feature = "cloud-files-shared-carrier")]
    #[doc(hidden)]
    pub fn from_pinned_connector(profile: ConnectionProfile, connector: OnionConnector) -> Self {
        Self {
            profile,
            carrier: Carrier::Pinned(connector),
            #[cfg(unix)]
            own: None,
            #[cfg(unix)]
            admitted: None,
        }
    }

    /// Use the exact managed journal for new visits. Previously issued
    /// tickets stay tied to their original connection and are never replayed.
    pub fn from_managed_rollover(
        profile: ConnectionProfile,
        owner: Arc<harw_session_remote::rollover::MountedRollover>,
    ) -> std::result::Result<Self, crate::RolloverError> {
        if !owner.matches_profile(&profile.0) {
            return Err(crate::RolloverError::Scope);
        }
        Ok(Self {
            profile,
            carrier: Carrier::Managed(owner),
            #[cfg(unix)]
            own: None,
            #[cfg(unix)]
            admitted: None,
        })
    }

    /// Start a new independent visit. References and tickets from other
    /// connections are invalid here, including when revisiting the same node.
    ///
    /// # Errors
    /// A missing route, unauthenticated peer or unmounted Files capability refuses the visit.
    pub async fn connect(&self) -> Result<CloudFilesVisit> {
        let mut options = ConnectOptions::new("Harwness Cloud Files");
        options.requested_caps = Some(ClientCaps::NONE);
        options.features = vec![features::CLOUD_FILES_V1.to_owned()];
        let stop = ConnectCancellation::new();
        let port = match &self.carrier {
            Carrier::Context(context) => {
                let connector = context
                    .onion_connector()
                    .await
                    .map_err(|_| CloudFilesError::Unavailable)?;
                self.connect_pinned(connector, options, &stop).await?
            }
            #[cfg(feature = "cloud-files-shared-carrier")]
            Carrier::Pinned(connector) => self.connect_pinned(connector, options, &stop).await?,
            Carrier::Managed(owner) => {
                let deadline = tokio::time::Instant::now() + RPC_TIMEOUT;
                owner
                    .synchronize_channel_before(deadline, &stop)
                    .await
                    .map_err(managed_failure)?;
                let purpose = crate::rollover::unique_purpose().map_err(managed_failure)?;
                let connection = owner
                    .acquire_channel(
                        harw_protocol::channel::ClientChannel::Files,
                        &purpose,
                        options,
                        deadline,
                        &stop,
                    )
                    .await
                    .map_err(managed_failure)?;
                RemotePort::from_rollover(connection, owner.clone())
            }
        };
        let connection = port.connection();
        let hello = connection.hello_ack();
        if connection.authenticated_node() != Some(self.profile.0.node_id()) {
            connection.abort_transport();
            return Err(CloudFilesError::IdentityChanged);
        }
        if hello.granted != ClientCaps::NONE
            || hello.wire_minor < wire::WIRE_MINOR
            || !hello
                .features
                .iter()
                .any(|name| name == features::CLOUD_FILES_V1)
        {
            connection.abort_transport();
            return Err(CloudFilesError::Unsupported);
        }
        let pin = harw_types::ContentDigest::of(self.profile.public_key());
        let source =
            RemoteSource::authenticated(self.profile.node_id().to_owned(), *pin.as_bytes());
        Ok(CloudFilesVisit(Arc::new(Visit {
            source,
            stop,
            port,
            serial: Mutex::new(()),
        })))
    }

    async fn connect_pinned(
        &self,
        connector: &harw_session_remote::OnionConnector,
        options: ConnectOptions,
        stop: &ConnectCancellation,
    ) -> Result<RemotePort> {
        Box::pin(connector.connect_files(&self.profile.0, options, stop))
            .await
            .map(RemotePort::new)
            .map_err(connect_failure)
    }
}

fn connect_failure(failure: harw_session_remote::ConnectFailure) -> CloudFilesError {
    match failure.kind() {
        harw_session_remote::ConnectFailureKind::PinMismatch => CloudFilesError::IdentityChanged,
        harw_session_remote::ConnectFailureKind::AuthorityDenied
        | harw_session_remote::ConnectFailureKind::AuthorityRevoked => CloudFilesError::NotShared,
        harw_session_remote::ConnectFailureKind::UnsupportedRoute => CloudFilesError::Unsupported,
        _ => CloudFilesError::Unavailable,
    }
}

fn managed_failure(error: crate::RolloverError) -> CloudFilesError {
    match error {
        crate::RolloverError::Scope => CloudFilesError::IdentityChanged,
        crate::RolloverError::Connect(failure) => connect_failure(failure),
        _ => CloudFilesError::Unavailable,
    }
}

struct Visit {
    source: RemoteSource,
    stop: ConnectCancellation,
    port: RemotePort,
    serial: Mutex<()>,
}

impl Visit {
    fn retire(&self) {
        self.stop.cancel();
        self.port.connection().abort_transport();
    }

    fn live(&self) -> Result<()> {
        if self.port.connection().peer_revoked() {
            Err(CloudFilesError::PeerRevoked)
        } else if self.stop.is_cancelled() || self.port.connection().route_retired() {
            Err(CloudFilesError::Retired)
        } else {
            Ok(())
        }
    }

    async fn call<T>(
        &self,
        request: impl Future<Output = std::result::Result<T, PortError>>,
    ) -> Result<T> {
        self.live()?;
        let _active = self.serial.try_lock().map_err(|_| CloudFilesError::Busy)?;
        // A cancelled pending binary pull cannot survive on this socket.
        struct Guard<'a>(Option<&'a Visit>);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                if let Some(visit) = self.0 {
                    visit.retire();
                }
            }
        }
        let mut pending = Guard(Some(self));
        let result = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Err(CloudFilesError::Retired),
            result = tokio::time::timeout(RPC_TIMEOUT, request) => result,
        }
        .map_err(|_| CloudFilesError::Unavailable)?;
        self.live()?;
        let reply = result.map_err(map_port)?;
        pending.0 = None;
        Ok(reply)
    }

    async fn command(&self, command: FilesCommand) -> Result<FilesReply> {
        match self.call(self.port.cloud_files(command)).await? {
            FilesReply::Failed { error } => Err(from_wire(error)),
            reply => Ok(reply),
        }
    }
}

impl Drop for Visit {
    fn drop(&mut self) {
        self.retire();
    }
}

/// One authenticated, connection-owned Files browse visit.
pub struct CloudFilesVisit(Arc<Visit>);

impl CloudFilesVisit {
    /// Origin and incarnation of exports, entries, cursors and transfers.
    #[must_use]
    pub fn source(&self) -> &RemoteSource {
        &self.0.source
    }

    /// Retire this Files socket and invalidate its outstanding references.
    pub fn retire(&self) {
        self.0.retire();
    }

    /// Checks local transport liveness for this visit.
    ///
    /// # Errors
    /// Returns an error after revocation or retirement.
    pub fn check_live(&self) -> Result<()> {
        self.0.live()
    }

    /// List only the exports the connected worker granted to this caller.
    ///
    /// # Errors
    /// Denial, revocation and invalid replies fail without falling back to another source.
    pub async fn exports(&self) -> Result<Vec<CloudFileExport>> {
        let FilesReply::Exports { exports } = self.0.command(FilesCommand::ListExports).await?
        else {
            return Err(CloudFilesError::Integrity);
        };
        let mut ids = HashSet::new();
        if exports.len() > MAX_EXPORTS
            || !exports
                .iter()
                .all(|e| selector(&e.id) && label(&e.label) && ids.insert(&e.id))
        {
            return Err(CloudFilesError::Integrity);
        }
        Ok(exports
            .into_iter()
            .map(|e| CloudFileExport {
                root: CloudDirectory {
                    source: self.0.source.clone(),
                    export: e.id,
                    entry: None,
                },
                label: e.label,
            })
            .collect())
    }

    /// Browse a typed directory from this visit, optionally continuing its exact page.
    ///
    /// # Errors
    /// A foreign or expired reference, or a changed directory, refuses the request.
    pub async fn list(
        &self,
        dir: &CloudDirectory,
        after: Option<&CloudFilesCursor>,
    ) -> Result<CloudFilesPage> {
        require_directory(&self.0.source, dir, after)?;
        let FilesReply::Directory {
            entries,
            next_cursor,
        } = self
            .0
            .command(FilesCommand::ListDirectory {
                export_id: dir.export.clone(),
                directory: dir.entry.clone(),
                hidden: false,
                cursor: after.map(|cursor| cursor.token.clone()),
            })
            .await?
        else {
            return Err(CloudFilesError::Integrity);
        };
        let mut ids = HashSet::new();
        if entries.len() > MAX_PAGE
            || next_cursor
                .as_deref()
                .is_some_and(|cursor| !selector(cursor))
            || !entries.iter().all(|e| {
                selector(&e.id) && ids.insert(&e.id) && label(&e.name) && selector(&e.revision)
            })
        {
            return Err(CloudFilesError::Integrity);
        }
        Ok(CloudFilesPage {
            entries: entries
                .into_iter()
                .map(|entry| CloudFileEntry {
                    parent: dir.clone(),
                    entry,
                })
                .collect(),
            next: next_cursor.map(|token| CloudFilesCursor {
                directory: dir.clone(),
                token,
            }),
        })
    }

    /// Open the exact listed file revision. This ticket is tied to this socket.
    ///
    /// # Errors
    /// A stale reference, grant change, size limit, or unrecognized reply stops the download.
    pub async fn download(&self, file: &CloudFileEntry) -> Result<CloudFileDownload> {
        let (ticket, size) = self.open_file(file).await?;
        Ok(CloudFileDownload {
            visit: self.0.clone(),
            ticket,
            transfer: Transfer::new(size),
            complete: false,
        })
    }

    /// Recheck that the exact file remains granted and unchanged on this
    /// connection. Useful before a consumer publishes a staged download.
    ///
    /// # Errors
    /// A changed file or revoked grant refuses delivery.
    pub async fn validate_file(&self, file: &CloudFileEntry) -> Result<()> {
        let (ticket, _) = self.open_file(file).await?;
        let reply = self.0.command(FilesCommand::Cancel { ticket }).await?;
        if reply != FilesReply::Cancelled {
            return Err(CloudFilesError::Integrity);
        }
        self.0.live()
    }

    async fn open_file(&self, file: &CloudFileEntry) -> Result<(String, u64)> {
        if file.parent.source != self.0.source || file.entry.kind != EntryKind::File {
            return Err(CloudFilesError::Stale);
        }
        if file
            .entry
            .size
            .is_some_and(|size| size > MAX_CLOUD_FILE_BYTES)
        {
            return Err(CloudFilesError::TooLarge);
        }
        let FilesReply::Opened { ticket, size } = self
            .0
            .command(FilesCommand::OpenFile {
                export_id: file.parent.export.clone(),
                entry: file.entry.id.clone(),
                expected_revision: file.entry.revision.clone(),
            })
            .await?
        else {
            return Err(CloudFilesError::Integrity);
        };
        if !selector(&ticket) || file.entry.size.is_some_and(|expected| size != expected) {
            self.retire();
            return Err(CloudFilesError::Integrity);
        }
        if size > MAX_CLOUD_FILE_BYTES {
            self.retire();
            return Err(CloudFilesError::TooLarge);
        }
        Ok((ticket, size))
    }
}

impl Drop for CloudFilesVisit {
    fn drop(&mut self) {
        self.retire();
    }
}

/// An export disclosed on the current authenticated visit.
#[derive(Clone)]
pub struct CloudFileExport {
    root: CloudDirectory,
    label: String,
}

impl CloudFileExport {
    /// Display label for this export.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Opaque root directory for this export.
    #[must_use]
    pub fn root(&self) -> CloudDirectory {
        self.root.clone()
    }
}

/// An opaque directory bound to one export and the current connection.
#[derive(Clone, PartialEq, Eq)]
pub struct CloudDirectory {
    source: RemoteSource,
    export: String,
    entry: Option<String>,
}

/// A listing continuation for the exact directory and visit.
#[derive(Clone)]
pub struct CloudFilesCursor {
    directory: CloudDirectory,
    token: String,
}

/// One bounded directory page.
#[non_exhaustive]
pub struct CloudFilesPage {
    /// Ordered visible entries.
    pub entries: Vec<CloudFileEntry>,
    /// Continuation, when another page is available.
    pub next: Option<CloudFilesCursor>,
}

/// A listed file or directory reference with its exact observed revision.
#[derive(Clone)]
pub struct CloudFileEntry {
    parent: CloudDirectory,
    entry: wire::FileEntry,
}

impl CloudFileEntry {
    /// Inert source-reported display name.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.entry.name
    }

    /// Size when known for a file.
    #[must_use]
    pub fn size(&self) -> Option<u64> {
        self.entry.size
    }

    /// Exact peer-reported revision used by Open.
    #[must_use]
    pub fn revision(&self) -> &str {
        &self.entry.revision
    }

    /// Child directory reference, when this entry is a directory.
    #[must_use]
    pub fn directory(&self) -> Option<CloudDirectory> {
        (self.entry.kind == EntryKind::Directory).then(|| CloudDirectory {
            source: self.parent.source.clone(),
            export: self.parent.export.clone(),
            entry: Some(self.entry.id.clone()),
        })
    }
}

/// A connection-bound, SHA-256-checked file transfer.
pub struct CloudFileDownload {
    visit: Arc<Visit>,
    ticket: String,
    transfer: Transfer,
    complete: bool,
}

impl CloudFileDownload {
    /// Verified file size returned by the exact Open.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.transfer.size
    }

    /// Pull the next bounded block on the original connection.
    /// The final block is returned only after checking the exact length and SHA-256.
    ///
    /// # Errors
    /// A stale ticket, revoked visit, timeout or integrity mismatch closes this attempt.
    pub async fn next_block(&mut self) -> Result<CloudFileBlock> {
        if self.complete {
            return Err(CloudFilesError::Stale);
        }
        let result = self
            .visit
            .call(self.visit.port.cloud_file_chunk(ChunkRequest {
                ticket: self.ticket.clone(),
                offset: self.transfer.offset,
            }))
            .await
            .and_then(|block| self.transfer.accept(block))
            .and_then(|block| {
                self.visit.live()?;
                Ok(block)
            });
        match result {
            Ok(block) => {
                self.complete = block.is_final();
                Ok(block)
            }
            Err(error) => {
                self.visit.retire();
                Err(error)
            }
        }
    }
}

impl Drop for CloudFileDownload {
    fn drop(&mut self) {
        if !self.complete {
            self.visit.retire();
        }
    }
}

fn require_directory(
    source: &RemoteSource,
    directory: &CloudDirectory,
    after: Option<&CloudFilesCursor>,
) -> Result<()> {
    (directory.source == *source && after.is_none_or(|cursor| cursor.directory == *directory))
        .then_some(())
        .ok_or(CloudFilesError::Stale)
}

fn selector(value: &str) -> bool {
    !value.is_empty() && value.len() <= 4096 && !value.chars().any(char::is_control)
}
fn label(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= 1024
        && value != "."
        && value != ".."
        && !value.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

fn from_wire(error: wire::FilesError) -> CloudFilesError {
    match error {
        wire::FilesError::NotShared => CloudFilesError::NotShared,
        wire::FilesError::Revoked => CloudFilesError::Revoked,
        wire::FilesError::Changed => CloudFilesError::Changed,
        wire::FilesError::TooLarge => CloudFilesError::TooLarge,
        wire::FilesError::Busy => CloudFilesError::Busy,
        wire::FilesError::Unavailable => CloudFilesError::Unavailable,
    }
}

fn map_port(error: PortError) -> CloudFilesError {
    wire::FilesError::from_port_error(&error).map_or_else(
        || {
            if matches!(error, PortError::Denied(_)) {
                CloudFilesError::NotShared
            } else {
                CloudFilesError::Integrity
            }
        },
        from_wire,
    )
}

/// File-browse or transfer failure scoped to this optional stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CloudFilesError {
    /// The authenticated peer did not match the reviewed pin.
    IdentityChanged,
    /// The worker does not negotiate Cloud Files.
    Unsupported,
    /// The file source could not be contacted or could not reply.
    Unavailable,
    /// This caller was not granted the export.
    NotShared,
    /// The server revoked this export or expired its reference.
    Revoked,
    /// An authenticated peer revocation was observed on the Files socket.
    PeerRevoked,
    /// The original directory or file revision changed.
    Changed,
    /// The requested export or file exceeded its bound.
    TooLarge,
    /// Another bounded operation is active.
    Busy,
    /// This visit has been cancelled or superseded.
    Retired,
    /// The reference belongs to another visit or cannot be used for this operation.
    Stale,
    /// A reply, length, offset or digest could not be verified.
    Integrity,
}

impl fmt::Display for CloudFilesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::IdentityChanged => "The pinned file source identity changed",
            Self::Unsupported => "Cloud Files is unavailable on this worker",
            Self::Unavailable => "The file source could not reply",
            Self::NotShared => "This export is not shared with the current caller",
            Self::Revoked => "The export grant or file reference expired",
            Self::PeerRevoked => "The authenticated Files bearer was revoked",
            Self::Changed => "The selected directory or file changed",
            Self::TooLarge => "The file or directory exceeds its supported limit",
            Self::Busy => "A file operation is already in progress",
            Self::Retired => "This Files visit has ended",
            Self::Stale => "Reload the current Files view before using this reference",
            Self::Integrity => "The file response failed integrity verification",
        })
    }
}
impl std::error::Error for CloudFilesError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_files_directories_and_cursors_do_not_cross_sockets_or_exports() {
        let first = RemoteSource::authenticated("worker".into(), [1; 32]);
        let second = RemoteSource::authenticated("worker".into(), [1; 32]);
        let root = CloudDirectory {
            source: first.clone(),
            export: "export-a".into(),
            entry: None,
        };
        let page = CloudFilesCursor {
            directory: root.clone(),
            token: "page".into(),
        };
        assert_eq!(require_directory(&first, &root, Some(&page)), Ok(()));
        assert_eq!(
            require_directory(&second, &root, None),
            Err(CloudFilesError::Stale)
        );
        let other_export = CloudDirectory {
            export: "export-b".into(),
            ..root.clone()
        };
        assert_eq!(
            require_directory(&first, &other_export, Some(&page)),
            Err(CloudFilesError::Stale)
        );
        let child = CloudDirectory {
            entry: Some("child".into()),
            ..root
        };
        assert_eq!(
            require_directory(&first, &child, Some(&page)),
            Err(CloudFilesError::Stale)
        );
    }
}
