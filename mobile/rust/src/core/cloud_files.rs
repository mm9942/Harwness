//! Read-only sessions to explicitly pinned file publishers. Each publisher gets its own
//! authenticated Onion connection; no chat session, direct endpoint or route fallback is used.
#[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::{collections::HashSet, future::Future, sync::Arc, time::Duration};

use aws_lc_rs::digest::{Context as Digest, SHA256};
use harw_protocol::{
    PortError, SessionPort,
    cloud_files::{
        ChunkRequest, EntryKind, FileChunk, FilesCommand, FilesError, FilesReply, MAX_CHUNK_BYTES,
    },
    session_wire::{ClientCaps, features},
};
use harw_session_remote::RemotePort;
#[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
use harw_session_remote::{
    ConnectFailureKind, RemoteConnection,
    channel_manager::UniqueChannelLease,
    rollover::RolloverError,
};
use tokio::{
    runtime::Handle,
    sync::{Mutex, OnceCell},
};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use super::{MobileCore, ValidatedProfile};
use crate::ServerProfile;

const MAX_FILE: u64 = 256 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(90);
#[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
static NEXT_FILE_VISIT: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum CloudBrowseError {
    #[error("Onion required")]
    OnionRequired,
    #[error("Invalid source profile")]
    InvalidProfile,
    #[error("Pinned source identity could not be verified")]
    IdentityChanged,
    #[error("Source unavailable")]
    Offline,
    #[error("Cloud Files unsupported")]
    Unsupported,
    #[error("No grant for this export")]
    NotShared,
    #[error("Grant revoked")]
    Revoked,
    #[error("Source changed")]
    Changed,
    #[error("Limit exceeded")]
    TooLarge,
    #[error("Source busy")]
    Busy,
    #[error("Transfer or integrity failure")]
    Transfer,
    #[error("Cancelled")]
    Cancelled,
}

type Result<T> = std::result::Result<T, CloudBrowseError>;
impl From<FilesError> for CloudBrowseError {
    fn from(e: FilesError) -> Self {
        match e {
            FilesError::NotShared => Self::NotShared,
            FilesError::Revoked => Self::Revoked,
            FilesError::Changed => Self::Changed,
            FilesError::TooLarge => Self::TooLarge,
            FilesError::Busy => Self::Busy,
            FilesError::Unavailable => Self::Offline,
        }
    }
}

fn port_error(e: PortError) -> CloudBrowseError {
    if let Some(error) = FilesError::from_port_error(&e) {
        return error.into();
    }
    match e {
        PortError::Denied(_) => CloudBrowseError::NotShared,
        PortError::Revoked => CloudBrowseError::Revoked,
        PortError::Transport(_) => CloudBrowseError::Offline,
        _ => CloudBrowseError::Transfer,
    }
}

#[derive(uniffi::Record)]
pub struct MobileFileExport {
    pub id: String,
    pub label: String,
}
#[derive(uniffi::Record)]
pub struct MobileFileEntry {
    pub reference: String,
    pub label: String,
    pub directory: bool,
    pub size: Option<u64>,
    pub revision: String,
}
#[derive(uniffi::Record)]
pub struct MobileFilePage {
    pub entries: Vec<MobileFileEntry>,
    pub next_cursor: Option<String>,
}
#[derive(uniffi::Record)]
pub struct MobileFileBlock {
    pub bytes: Vec<u8>,
    pub final_sha256: Option<Vec<u8>>,
}

#[derive(uniffi::Object)]
pub struct MobileFileSource {
    runtime: Handle,
    dialer: super::Dialer,
    local: harw_node_transport::LocalNode,
    anchor: ValidatedProfile,
    target: ValidatedProfile,
    #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
    visit: u64,
    port: OnceCell<FileLink>,
    stop: CancellationToken,
}

struct FileLink {
    port: RemotePort,
    #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
    managed: Option<ManagedFileLease>,
}

#[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
struct ManagedFileLease {
    role: Arc<super::route::managed::ProfileRollover>,
    _lease: UniqueChannelLease<RemoteConnection>,
}

#[uniffi::export]
impl MobileCore {
    /// The platform owns the pin list and visit lifetime. Validating the supplied anchors
    /// here also checks node labels, public keys and canonical v3 Onion locators.
    pub fn cloud_file_source(
        &self,
        anchor: ServerProfile,
        target: ServerProfile,
    ) -> Result<Arc<MobileFileSource>> {
        let anchor = ValidatedProfile::new(anchor).map_err(|_| CloudBrowseError::InvalidProfile)?;
        let target = ValidatedProfile::new(target).map_err(|_| CloudBrowseError::InvalidProfile)?;
        if target.onion.is_none() {
            return Err(CloudBrowseError::OnionRequired);
        }
        if target.expected_node == *self.local.node_id() {
            return Err(CloudBrowseError::InvalidProfile);
        }
        let runtime = self
            .runtime
            .as_ref()
            .ok_or(CloudBrowseError::Offline)?
            .handle()
            .clone();
        Ok(Arc::new(MobileFileSource {
            runtime,
            dialer: self.shared.dialer.clone(),
            local: self.local.clone(),
            anchor,
            target,
            #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
            visit: NEXT_FILE_VISIT
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |visit| visit.checked_add(1))
                .map_err(|_| CloudBrowseError::Offline)?,
            port: OnceCell::new(),
            stop: CancellationToken::new(),
        }))
    }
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

async fn scoped<T: Send + 'static>(
    rt: &Handle,
    stop: CancellationToken,
    timeout: Duration,
    op: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    let task = rt.spawn(async move {
        tokio::select! { biased;
            () = stop.cancelled() => Err(CloudBrowseError::Cancelled),
            result = tokio::time::timeout(timeout, op) => result.unwrap_or(Err(CloudBrowseError::Offline)),
        }
    });
    AbortOnDropHandle::new(task)
        .await
        .map_err(|_| CloudBrowseError::Offline)?
}

impl MobileFileSource {
    async fn connected(&self) -> Result<&RemotePort> {
        let link = self
            .port
            .get_or_try_init(|| async {
                let mut options = harw_session_remote::ConnectOptions::new("Harw Cloud Files");
                options.requested_caps = Some(ClientCaps::NONE);
                options.features = vec![features::CLOUD_FILES_V1.to_owned()];
                #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
                if let Some(role) = self.dialer.managed_for(&self.target, &self.local) {
                    return self.connect_managed_files(role, options).await;
                }
                let connection = self
                    .dialer
                    .connect_file_source(&self.anchor, &self.target, &self.local, options)
                    .await?;
                let ack = connection.hello_ack();
                if ack.wire_minor < harw_protocol::cloud_files::WIRE_MINOR
                    || !ack.features.iter().any(|f| f == features::CLOUD_FILES_V1)
                {
                    return Err(CloudBrowseError::Unsupported);
                }
                Ok(FileLink {
                    port: RemotePort::new(connection),
                    #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
                    managed: None,
                })
            })
            .await?;
        self.current_port(link)
    }

    fn current_port<'a>(&self, link: &'a FileLink) -> Result<&'a RemotePort> {
        if self.stop.is_cancelled() {
            return Err(CloudBrowseError::Cancelled);
        }
        #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
        {
            let active = self.dialer.managed_for(&self.target, &self.local);
            let same_role = match (active, &link.managed) {
                (Some(active), Some(saved)) => Arc::ptr_eq(&active, &saved.role),
                (None, None) => true,
                _ => false,
            };
            if !same_role {
                link.port.connection().abort_transport();
                return Err(CloudBrowseError::Revoked);
            }
        }
        if link.port.connection().route_retired() {
            return Err(CloudBrowseError::Offline);
        }
        Ok(&link.port)
    }

    #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
    async fn connect_managed_files(
        &self,
        role: Arc<super::route::managed::ProfileRollover>,
        mut options: harw_session_remote::ConnectOptions,
    ) -> Result<FileLink> {
        let lifetime = self
            .dialer
            .bind_managed(&self.anchor, &role)
            .map_err(managed_connect_error)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
        let cancellation = self.stop.child_token();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        let purpose = self.visit.to_be_bytes();
        options.limits.hello_timeout = super::route::ONION_HELLO_TIMEOUT;
        // The socket and any connection-bound download tickets belong to this visit.
        let mut lease = None;
        let acquire = async {
            role.owner
                .synchronize_channel_before(deadline, &cancellation)
                .await?;
            role.owner
                .acquire_visit(
                    harw_protocol::channel::ClientChannel::Files,
                    &purpose,
                    options,
                    deadline,
                    &cancellation,
                    &mut lease,
                )
                .await
        };
        let connection = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Err(CloudBrowseError::Cancelled),
            () = lifetime.retired() => return Err(CloudBrowseError::Offline),
            result = acquire => result.map_err(|error| match error {
                RolloverError::Connect(error) => managed_connect_error(error),
                RolloverError::Scope | RolloverError::Signature | RolloverError::Checkpoint => {
                    CloudBrowseError::IdentityChanged
                }
                RolloverError::Unsupported => CloudBrowseError::Unsupported,
                _ => CloudBrowseError::Offline,
            })?,
        };
        if lifetime.is_retired() || connection.route_retired() {
            return Err(CloudBrowseError::Offline);
        }
        Ok(FileLink {
            port: RemotePort::from_rollover_session(connection, role.owner.clone()),
            managed: Some(ManagedFileLease {
                role,
                _lease: lease.ok_or(CloudBrowseError::Offline)?,
            }),
        })
    }

    async fn command(self: &Arc<Self>, cmd: FilesCommand) -> Result<FilesReply> {
        let source = self.clone();
        // Cold Arti bootstrap/dial and authenticated upgrade have their own deadlines.
        let timeout = if self.port.get().is_some() {
            DEADLINE
        } else {
            Duration::from_secs(340)
        };
        scoped(&self.runtime, self.stop.clone(), timeout, async move {
            match source
                .connected()
                .await?
                .cloud_files(cmd)
                .await
                .map_err(port_error)?
            {
                FilesReply::Failed { error } => Err(error.into()),
                reply => Ok(reply),
            }
        })
        .await
    }
}

#[uniffi::export]
impl MobileFileSource {
    pub fn invalidate(&self) {
        self.stop.cancel();
        if let Some(link) = self.port.get() {
            link.port.connection().abort_transport();
        }
    }

    pub async fn list_exports(self: Arc<Self>) -> Result<Vec<MobileFileExport>> {
        let FilesReply::Exports { exports } = self.command(FilesCommand::ListExports).await? else {
            return Err(CloudBrowseError::Transfer);
        };
        let mut ids = HashSet::new();
        if exports.len() > 128
            || !exports
                .iter()
                .all(|e| selector(&e.id) && label(&e.label) && ids.insert(&e.id))
        {
            return Err(CloudBrowseError::Transfer);
        }
        Ok(exports
            .into_iter()
            .map(|e| MobileFileExport {
                id: e.id,
                label: e.label,
            })
            .collect())
    }
    pub async fn list_directory(
        self: Arc<Self>,
        export_id: String,
        directory: Option<String>,
        hidden: bool,
        cursor: Option<String>,
    ) -> Result<MobileFilePage> {
        let FilesReply::Directory {
            entries,
            next_cursor,
        } = self
            .command(FilesCommand::ListDirectory {
                export_id,
                directory,
                hidden,
                cursor,
            })
            .await?
        else {
            return Err(CloudBrowseError::Transfer);
        };
        let mut ids = HashSet::new();
        if entries.len() > 128
            || next_cursor.as_deref().is_some_and(|c| !selector(c))
            || !entries.iter().all(|e| {
                selector(&e.id) && ids.insert(&e.id) && label(&e.name) && selector(&e.revision)
            })
        {
            return Err(CloudBrowseError::Transfer);
        }
        Ok(MobileFilePage {
            entries: entries
                .into_iter()
                .map(|e| MobileFileEntry {
                    reference: e.id,
                    label: e.name,
                    directory: e.kind == EntryKind::Directory,
                    size: e.size,
                    revision: e.revision,
                })
                .collect(),
            next_cursor,
        })
    }
    pub async fn open_file(
        self: Arc<Self>,
        export_id: String,
        entry: String,
        revision: String,
    ) -> Result<Arc<MobileFileDownload>> {
        let FilesReply::Opened { ticket, size } = self
            .command(FilesCommand::OpenFile {
                export_id,
                entry,
                expected_revision: revision,
            })
            .await?
        else {
            return Err(CloudBrowseError::Transfer);
        };
        if !selector(&ticket) {
            return Err(CloudBrowseError::Transfer);
        }
        let download = Arc::new(MobileFileDownload {
            stop: self.stop.child_token(),
            source: self,
            ticket,
            size,
            transfer: Mutex::new(Transfer::new(size)),
        });
        if size > MAX_FILE {
            download.cancel_transfer();
            return Err(CloudBrowseError::TooLarge);
        }
        Ok(download)
    }
}

struct Transfer {
    size: u64,
    offset: u64,
    digest: Option<Digest>,
}
impl Transfer {
    fn new(size: u64) -> Self {
        Self {
            size,
            offset: 0,
            digest: Some(Digest::new(&SHA256)),
        }
    }
    fn accept(&mut self, chunk: FileChunk) -> Result<MobileFileBlock> {
        let end = self
            .offset
            .checked_add(chunk.bytes.len() as u64)
            .ok_or(CloudBrowseError::Transfer)?;
        if chunk.offset != self.offset
            || chunk.bytes.len() > MAX_CHUNK_BYTES
            || end > self.size
            || (chunk.bytes.is_empty() && chunk.final_sha256.is_none())
            || (chunk.final_sha256.is_some() && end != self.size)
        {
            return Err(CloudBrowseError::Transfer);
        }
        self.digest
            .as_mut()
            .ok_or(CloudBrowseError::Transfer)?
            .update(&chunk.bytes);
        if let Some(expected) = chunk.final_sha256 {
            if self
                .digest
                .take()
                .ok_or(CloudBrowseError::Transfer)?
                .finish()
                .as_ref()
                != expected
            {
                return Err(CloudBrowseError::Transfer);
            }
        }
        self.offset = end;
        Ok(MobileFileBlock {
            bytes: chunk.bytes,
            final_sha256: chunk.final_sha256.map(|h| h.to_vec()),
        })
    }
}

#[derive(uniffi::Object)]
pub struct MobileFileDownload {
    source: Arc<MobileFileSource>,
    stop: CancellationToken,
    ticket: String,
    size: u64,
    transfer: Mutex<Transfer>,
}
#[uniffi::export]
impl MobileFileDownload {
    pub fn size_bytes(&self) -> u64 {
        self.size
    }
    pub fn cancel_transfer(&self) {
        if self.stop.is_cancelled() {
            return;
        }
        self.stop.cancel();
        let source = self.source.clone();
        let ticket = self.ticket.clone();
        self.source.runtime.spawn(async move {
            let _ = source.command(FilesCommand::Cancel { ticket }).await;
        });
    }
    pub async fn next_block(self: Arc<Self>) -> Result<MobileFileBlock> {
        let this = self.clone();
        let result = scoped(
            &self.source.runtime,
            self.stop.clone(),
            DEADLINE,
            async move {
                let mut state = this
                    .transfer
                    .try_lock()
                    .map_err(|_| CloudBrowseError::Busy)?;
                if state.digest.is_none() {
                    return Err(CloudBrowseError::Transfer);
                }
                let link = this.source.port.get().ok_or(CloudBrowseError::Offline)?;
                let block = this
                    .source
                    .current_port(link)?
                    .cloud_file_chunk(ChunkRequest {
                        ticket: this.ticket.clone(),
                        offset: state.offset,
                    })
                    .await
                    .map_err(port_error)?;
                state.accept(block)
            },
        )
        .await;
        if result.is_err() {
            self.cancel_transfer();
        } else if result.as_ref().is_ok_and(|b| b.final_sha256.is_some()) {
            self.stop.cancel();
        }
        result
    }
}

#[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
fn managed_connect_error(error: harw_session_remote::ConnectFailure) -> CloudBrowseError {
    match error.kind() {
        ConnectFailureKind::PinMismatch => CloudBrowseError::IdentityChanged,
        ConnectFailureKind::AuthorityDenied => CloudBrowseError::NotShared,
        ConnectFailureKind::AuthorityRevoked => CloudBrowseError::Revoked,
        ConnectFailureKind::UnsupportedRoute => CloudBrowseError::Unsupported,
        _ => CloudBrowseError::Offline,
    }
}

impl Drop for MobileFileDownload {
    fn drop(&mut self) {
        self.cancel_transfer();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn block(offset: u64, bytes: &[u8], digest: Option<[u8; 32]>) -> FileChunk {
        FileChunk {
            offset,
            bytes: bytes.to_vec(),
            final_sha256: digest,
        }
    }
    #[test]
    fn final_length_offset_and_digest_must_match_one_complete_file() {
        let mut transfer = Transfer::new(3);
        assert!(transfer.accept(block(1, b"a", None)).is_err());
        assert!(transfer.accept(block(0, b"abcd", None)).is_err());
        assert!(transfer.accept(block(0, b"", None)).is_err());
        assert!(transfer.accept(block(0, b"a", Some([0; 32]))).is_err());
        assert!(transfer.accept(block(0, b"a", None)).is_ok());
        assert!(transfer.accept(block(1, b"bc", Some([0; 32]))).is_err());
        let digest = aws_lc_rs::digest::digest(&SHA256, b"abc");
        let mut good = Transfer::new(3);
        good.accept(block(0, b"abc", None)).unwrap();
        assert!(
            good.accept(block(3, b"", Some(digest.as_ref().try_into().unwrap())))
                .is_ok()
        );
        assert!(good.accept(block(3, b"", Some([0; 32]))).is_err());
    }
}
