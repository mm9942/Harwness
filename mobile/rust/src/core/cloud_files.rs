//! Read-only sessions to explicitly pinned file publishers. Each publisher gets its own
//! authenticated Onion connection; no chat session, direct endpoint or route fallback is used.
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
use harw_session_remote::{ConnectOptions, RemotePort};
use tokio::{runtime::Handle, sync::Mutex};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use super::{MobileCore, ValidatedProfile};
use crate::ServerProfile;

const MAX_FILE: u64 = 256 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(90);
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
        _ => CloudBrowseError::Transfer,
    }
}

#[derive(uniffi::Record)]
pub struct MobileFileExport {
    pub id: String,
    pub label: String,
    pub absolute_path: Option<String>,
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
    managed: Option<Arc<super::route::managed::ProfileRollover>>,
    scope: u64,
    stop: CancellationToken,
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
        let scope = NEXT_FILE_VISIT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| CloudBrowseError::Offline)?;
        Ok(Arc::new(MobileFileSource {
            runtime,
            dialer: self.shared.dialer.clone(),
            local: self.local.clone(),
            anchor,
            #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
            managed: self.shared.dialer.managed_for(&target, &self.local),
            target,
            scope,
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

/// If an optional call leaves before its reply, retire its exact carrier.
async fn file_request<T>(
    port: &RemotePort,
    request: impl Future<Output = std::result::Result<T, PortError>>,
) -> Result<T> {
    struct Pending<'a>(Option<&'a RemotePort>);

    impl Drop for Pending<'_> {
        fn drop(&mut self) {
            if let Some(port) = self.0 {
                port.connection().abort_transport();
            }
        }
    }

    let mut pending = Pending(Some(port));
    let result = request.await;
    pending.0 = None;
    result.map_err(port_error)
}

fn file_options() -> ConnectOptions {
    let mut options = ConnectOptions::new("Harw Cloud Files");
    options.requested_caps = Some(ClientCaps::NONE);
    options.features = vec![features::CLOUD_FILES_V1.to_owned()];
    options
}

impl MobileFileSource {
    fn current_role(&self) -> bool {
        #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
        if let Some(active) = self.dialer.managed_for(&self.target, &self.local) {
            return self
                .managed
                .as_ref()
                .is_some_and(|expected| Arc::ptr_eq(expected, &active));
        } else {
            return self.managed.is_none();
        }
        #[cfg(not(all(unix, feature = "android-vpn", feature = "onion")))]
        true
    }

    fn require_current(&self, port: &RemotePort) -> Result<()> {
        if !self.current_role() {
            port.connection().abort_transport();
            return Err(CloudBrowseError::Revoked);
        }
        if port.connection().route_retired() {
            return Err(CloudBrowseError::Offline);
        }
        Ok(())
    }

    async fn connected(&self) -> Result<RemotePort> {
        if !self.current_role() {
            return Err(CloudBrowseError::Revoked);
        }
        let connection = self
            .dialer
            .connect_file_source(
                &self.anchor,
                &self.target,
                &self.local,
                file_options(),
                self.scope,
                &self.stop,
            )
            .await?;
        let ack = connection.hello_ack();
        if ack.wire_minor < harw_protocol::cloud_files::WIRE_MINOR
            || !ack.features.iter().any(|f| f == features::CLOUD_FILES_V1)
        {
            return Err(CloudBrowseError::Unsupported);
        }
        let port = RemotePort::from_shared(connection);
        self.require_current(&port)?;
        Ok(port)
    }

    async fn command(self: &Arc<Self>, cmd: FilesCommand) -> Result<FilesReply> {
        self.command_bound(cmd).await.map(|(reply, _)| reply)
    }

    async fn command_bound(
        self: &Arc<Self>,
        cmd: FilesCommand,
    ) -> Result<(FilesReply, RemotePort)> {
        let source = self.clone();
        // Bound both cold acquisition and the exact operation independently.
        scoped(
            &self.runtime,
            self.stop.clone(),
            Duration::from_secs(340),
            async move {
                let port = source.connected().await?;
                let reply =
                    tokio::time::timeout(DEADLINE, file_request(&port, port.cloud_files(cmd)))
                        .await
                        .map_err(|_| CloudBrowseError::Offline)??;
                source.require_current(&port)?;
                match reply {
                    FilesReply::Failed { error } => Err(error.into()),
                    reply => Ok((reply, port)),
                }
            },
        )
        .await
    }
}

impl Drop for MobileFileSource {
    fn drop(&mut self) {
        self.invalidate();
    }
}

#[uniffi::export]
impl MobileFileSource {
    pub fn invalidate(&self) {
        self.stop.cancel();
        self.dialer
            .retire_file_source(&self.target, &self.local, self.scope, &file_options());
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
                absolute_path: e.absolute_path.filter(|path| {
                    path.starts_with('/')
                        && selector(path)
                        && !path.contains([
                            '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}',
                            '\u{2067}', '\u{2068}', '\u{2069}',
                        ])
                        && !path.split('/').any(|part| matches!(part, "." | ".."))
                }),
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
        let (FilesReply::Opened { ticket, size }, port) = self
            .command_bound(FilesCommand::OpenFile {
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
            port,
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
    port: RemotePort,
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
        let port = self.port.clone();
        let ticket = self.ticket.clone();
        self.source.runtime.spawn(async move {
            let _ = tokio::time::timeout(
                DEADLINE,
                file_request(&port, port.cloud_files(FilesCommand::Cancel { ticket })),
            )
            .await;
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
                this.source.require_current(&this.port)?;
                let block = file_request(
                    &this.port,
                    this.port.cloud_file_chunk(ChunkRequest {
                        ticket: this.ticket.clone(),
                        offset: state.offset,
                    }),
                )
                .await?;
                this.source.require_current(&this.port)?;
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
