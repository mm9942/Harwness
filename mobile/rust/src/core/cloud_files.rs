//! Sessions to explicitly pinned file publishers. Each publisher gets its own
//! authenticated Onion connections; no chat session, direct endpoint or route fallback is used.
//!
//! Reading over Cloud Files v1 is in this file. The [`changes`] and [`transfers`] use the
//! sealed frames of v2, for which [`FileCarrier`] supplies the connections.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::{collections::HashSet, future::Future, sync::Arc, time::Duration};

use aws_lc_rs::digest::{Context as Digest, SHA256};
use harw_protocol::{
    PortError, SessionPort,
    cloud_files::{
        ChunkRequest, EntryKind, FileChunk, FilesCommand, FilesError, FilesReply, MAX_CHUNK_BYTES,
    },
    cloud_files_v2::{HostRefusal, SealedFileFrame},
    e2ee::credential::MESSAGE_PUBLIC_KEY_BYTES,
    session_wire::{ClientCaps, features},
};
use harw_sealed_files::client::{
    CarrierError, CarrierFuture, FrameCarrier, FrameLane, HostClient, HostError, Lane,
};
use harw_sealed_files::keys::FileEnd;
use harw_session_remote::{ConnectOptions, RemotePort};
use tokio::{
    runtime::Handle,
    sync::{Mutex, OnceCell},
};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use super::{MobileCore, ValidatedProfile};
use crate::ServerProfile;

mod changes;
mod transfers;

pub use changes::{
    MobileExpectedFile, MobileFileChange, MobileFileChangeResult, MobileFileMatch,
    MobileFileOperation, MobileFilePath, MobileFileSearch, MobileFileText, MobileFolderFile,
    MobileFolderFiles, MobileHostExport, MobilePathEntry, MobilePathPage, MobileTextChange,
    MobileTextPreview, MobileTextRebase, MobileTrashEntry, MobileTrashPage,
};
pub use transfers::{
    MobileCancelEnd, MobileCopy, MobileCopyFile, MobileDownload, MobileDownloadFile,
    MobileLocalRule, MobileTargetRule, MobileTransfer, MobileTransferError, MobileTransferFailure,
    MobileTransferFile, MobileTransferHost, MobileTransferKind, MobileTransferRun,
    MobileTransferState, MobileTransfers, MobileUpload, MobileUploadFile, TransferFileError,
    TransferFiles, TransferListener, TransferSink, TransferSource,
};

const MAX_FILE: u64 = 256 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(90);
/// Limit of cold acquisition and one operation together.
const CALL_DEADLINE: Duration = Duration::from_secs(340);
/// An additional lane is given up earlier: the transfer goes on without it.
const EXTRA_LANE_DEADLINE: Duration = Duration::from_secs(90);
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
    #[error("Writing is not allowed")]
    NotWritable,
    #[error("Name already exists")]
    Exists,
    #[error("Folder is not empty")]
    NotEmpty,
    #[error("Load the folder again")]
    Reload,
    #[error("No space left on the source")]
    NoSpace,
    #[error("Patch does not fit at line {line}")]
    PatchMismatch { line: u64 },
    #[error("File attributes cannot be kept")]
    CannotKeepAttributes,
    #[error("Folder holds a protected path")]
    HoldsPrivatePath,
    #[error("Folder holds {count} hidden entries")]
    HiddenContent { count: u64 },
    #[error("No trash available")]
    NoTrash,
    /// Final: the source cannot say whether the change was made. Only read the
    /// current state; never send this change again.
    #[error("Outcome unknown")]
    OutcomeUnknown,
    #[error("Another change used this ID")]
    Conflict,
    #[error("Not available at the moment")]
    Unavailable,
    /// The change may have been made. Only the identical change with the same
    /// ID may be sent again; the source then looks it up.
    #[error("No answer; the change may have been made")]
    Unanswered,
    #[error("Keys are locked")]
    Locked,
    #[error("Sealed visit refused")]
    VisitRefused,
    #[error("Invalid request")]
    Invalid,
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

impl From<HostRefusal> for CloudBrowseError {
    fn from(refusal: HostRefusal) -> Self {
        match refusal {
            HostRefusal::NotShared => Self::NotShared,
            HostRefusal::Revoked => Self::Revoked,
            HostRefusal::NotWritable => Self::NotWritable,
            HostRefusal::Changed => Self::Changed,
            HostRefusal::Exists => Self::Exists,
            HostRefusal::NotEmpty => Self::NotEmpty,
            HostRefusal::Reload => Self::Reload,
            HostRefusal::Busy => Self::Busy,
            HostRefusal::TooLarge => Self::TooLarge,
            HostRefusal::NoSpace => Self::NoSpace,
            HostRefusal::PatchMismatch { line } => Self::PatchMismatch { line },
            HostRefusal::CannotKeepAttributes => Self::CannotKeepAttributes,
            HostRefusal::HoldsPrivatePath => Self::HoldsPrivatePath,
            HostRefusal::HiddenContent { count } => Self::HiddenContent { count },
            HostRefusal::NoTrash => Self::NoTrash,
            HostRefusal::OutcomeUnknown => Self::OutcomeUnknown,
            HostRefusal::Conflict => Self::Conflict,
            HostRefusal::Unsupported => Self::Unsupported,
            HostRefusal::Unavailable => Self::Unavailable,
        }
    }
}

impl From<HostError> for CloudBrowseError {
    fn from(error: HostError) -> Self {
        match error {
            HostError::Busy | HostError::LaneRefused => Self::Busy,
            HostError::Offline => Self::Offline,
            HostError::Unanswered => Self::Unanswered,
            HostError::Unsupported => Self::Unsupported,
            HostError::Revoked => Self::Revoked,
            HostError::IdentityChanged => Self::IdentityChanged,
            HostError::Locked => Self::Locked,
            HostError::VisitRefused => Self::VisitRefused,
            HostError::Invalid => Self::Invalid,
            HostError::Protocol => Self::Transfer,
            HostError::Refused(refusal) => refusal.into(),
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

/// The pinned way to one publisher.
#[derive(Clone)]
struct SourceRoute {
    dialer: super::Dialer,
    local: harw_node_transport::LocalNode,
    anchor: ValidatedProfile,
    target: ValidatedProfile,
    #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
    managed: Option<Arc<super::route::managed::ProfileRollover>>,
}

#[derive(uniffi::Object)]
pub struct MobileFileSource {
    runtime: Handle,
    route: SourceRoute,
    scope: u64,
    stop: CancellationToken,
    /// Keys for sealed files. Without them this source only reads over v1.
    home: Option<Arc<transfers::FilesHome>>,
    /// Shares the connection of `scope` with the v1 calls.
    client: OnceCell<Arc<HostClient>>,
}

/// A number that no other visit or lane of this process has. Two lanes with
/// one number would share a connection.
fn next_visit() -> Result<u64> {
    NEXT_FILE_VISIT
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.checked_add(1)
        })
        .map_err(|_| CloudBrowseError::Offline)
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
        let route = SourceRoute::checked(&self.shared.dialer, &self.local, anchor, target)?;
        let runtime = self
            .runtime
            .as_ref()
            .ok_or(CloudBrowseError::Offline)?
            .handle()
            .clone();
        MobileFileSource::create(runtime, route, None, CancellationToken::new())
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

/// Whether an absolute path of the publisher can be shown as it is.
fn plain_absolute_path(path: &str) -> bool {
    path.starts_with('/')
        && selector(path)
        && !path.contains([
            '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2067}',
            '\u{2068}', '\u{2069}',
        ])
        && !path.split('/').any(|part| matches!(part, "." | ".."))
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

impl SourceRoute {
    fn new(
        dialer: super::Dialer,
        local: harw_node_transport::LocalNode,
        anchor: ValidatedProfile,
        target: ValidatedProfile,
    ) -> Self {
        Self {
            #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
            managed: dialer.managed_for(&target, &local),
            dialer,
            local,
            anchor,
            target,
        }
    }

    /// The way to `target`, if both profiles are valid and name another node
    /// that is reached through Onion.
    fn checked(
        dialer: &super::Dialer,
        local: &harw_node_transport::LocalNode,
        anchor: ServerProfile,
        target: ServerProfile,
    ) -> Result<Self> {
        let anchor = ValidatedProfile::new(anchor).map_err(|_| CloudBrowseError::InvalidProfile)?;
        let target = ValidatedProfile::new(target).map_err(|_| CloudBrowseError::InvalidProfile)?;
        if target.onion.is_none() {
            return Err(CloudBrowseError::OnionRequired);
        }
        if target.expected_node == *local.node_id() {
            return Err(CloudBrowseError::InvalidProfile);
        }
        Ok(Self::new(dialer.clone(), local.clone(), anchor, target))
    }

    /// The same way with the managed route that is mounted now.
    fn renewed(&self) -> Self {
        Self::new(
            self.dialer.clone(),
            self.local.clone(),
            self.anchor.clone(),
            self.target.clone(),
        )
    }

    fn same_authority(&self, other: &Self) -> bool {
        self.anchor.same_route_authority(&other.anchor)
            && self.target.same_route_authority(&other.target)
    }

    fn host_end(&self) -> Result<FileEnd> {
        let key = hex::decode(&self.target.profile.server_public_key_hex)
            .map_err(|_| CloudBrowseError::InvalidProfile)?;
        Ok(FileEnd {
            node: self.target.expected_node.clone(),
            fingerprint: harw_node_transport::node_key_fingerprint(&key)
                .ok_or(CloudBrowseError::InvalidProfile)?,
        })
    }

    fn client_end(&self) -> Result<FileEnd> {
        Ok(FileEnd {
            node: self.local.node_id().clone(),
            fingerprint: harw_node_transport::node_key_fingerprint(&self.local.identity.public_key)
                .ok_or(CloudBrowseError::InvalidProfile)?,
        })
    }

    fn current(&self) -> bool {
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
        if !self.current() {
            port.connection().abort_transport();
            return Err(CloudBrowseError::Revoked);
        }
        if port.connection().route_retired() {
            return Err(CloudBrowseError::Offline);
        }
        Ok(())
    }

    async fn connect(&self, scope: u64, lane: u8, stop: &CancellationToken) -> Result<RemotePort> {
        if !self.current() {
            return Err(CloudBrowseError::Revoked);
        }
        let connection = self
            .dialer
            .connect_file_lane(
                &self.anchor,
                &self.target,
                &self.local,
                file_options(),
                scope,
                lane,
                stop,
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

    fn retire(&self, scope: u64) {
        self.dialer
            .retire_file_source(&self.target, &self.local, scope, &file_options());
    }
}

/// Connections for the sealed frames to one publisher.
struct FileCarrier {
    route: SourceRoute,
    host: FileEnd,
    /// Visit numbers of [`Lane::Browse`] and the transfer lanes behind it. A
    /// lane without a number is not offered.
    scopes: [Option<u64>; 4],
    /// Take the managed route as it is at each new connection. A browsing visit
    /// ends with its route instead.
    follows: bool,
    stop: CancellationToken,
    /// The publisher showed another identity. Nothing is dialed any more.
    changed: AtomicBool,
    home: Arc<transfers::FilesHome>,
    runtime: Handle,
}

impl FileCarrier {
    /// Only the browsing lane, on the visit number of the v1 calls: both share
    /// one connection.
    fn browsing(source: &MobileFileSource, host: FileEnd, home: Arc<transfers::FilesHome>) -> Self {
        Self {
            route: source.route.clone(),
            host,
            scopes: [Some(source.scope), None, None, None],
            follows: false,
            stop: source.stop.clone(),
            changed: AtomicBool::new(false),
            home,
            runtime: source.runtime.clone(),
        }
    }

    /// All lanes, on visit numbers of their own. `stop` is only for this carrier.
    fn transfers(
        route: SourceRoute,
        host: FileEnd,
        stop: CancellationToken,
        home: Arc<transfers::FilesHome>,
        runtime: Handle,
    ) -> Self {
        Self {
            route,
            host,
            scopes: std::array::from_fn(|_| next_visit().ok()),
            follows: true,
            stop,
            changed: AtomicBool::new(false),
            home,
            runtime,
        }
    }

    fn retire_scopes(&self) {
        for scope in self.scopes.into_iter().flatten() {
            self.route.retire(scope);
        }
    }

    /// End everything at once, also what is still dialing.
    fn end(&self) {
        self.stop.cancel();
        self.retire_scopes();
    }

    fn identity_changed(&self) -> CarrierError {
        self.changed.store(true, Ordering::Release);
        self.retire_scopes();
        CarrierError::IdentityChanged
    }

    async fn open(&self, lane: Lane) -> std::result::Result<Arc<dyn FrameLane>, CarrierError> {
        if self.changed.load(Ordering::Acquire) {
            return Err(CarrierError::IdentityChanged);
        }
        if self.stop.is_cancelled() {
            return Err(CarrierError::Offline);
        }
        let (index, number) = match lane {
            Lane::Browse => (0, 0),
            Lane::Transfer(number) => (usize::from(number) + 1, number),
        };
        let scope = self
            .scopes
            .get(index)
            .copied()
            .flatten()
            .ok_or(CarrierError::LaneRefused)?;
        let extra = number > 0;
        let route = if self.follows {
            self.route.renewed()
        } else {
            self.route.clone()
        };
        let dial = route.connect(scope, number, &self.stop);
        let dialed = if extra {
            let Ok(dialed) = tokio::time::timeout(EXTRA_LANE_DEADLINE, dial).await else {
                route.retire(scope);
                return Err(CarrierError::LaneRefused);
            };
            dialed
        } else {
            dial.await
        };
        let port = dialed.map_err(|error| match lane_error(error, extra) {
            CarrierError::IdentityChanged => self.identity_changed(),
            // Only the managed route moved on while dialing. The next attempt takes the new one.
            CarrierError::Revoked if self.follows && !route.current() => CarrierError::Offline,
            error => error,
        })?;
        if !port.connection().cloud_files_v2() {
            // A browsing visit goes on over v1.
            if self.follows {
                port.connection().abort_transport();
            }
            return Err(CarrierError::Unsupported);
        }
        let Some(node) = port.connection().authenticated_node().cloned() else {
            return Err(self.identity_changed());
        };
        // The connector accepts a Files connection only if the peer proved the
        // pinned key, so the fingerprint of the pin is that of this peer.
        let peer = FileEnd {
            node,
            fingerprint: self.host.fingerprint,
        };
        Ok(Arc::new(FileLane { port, route, peer }))
    }
}

impl FrameCarrier for FileCarrier {
    fn lane(&self, lane: Lane) -> CarrierFuture<'_, Arc<dyn FrameLane>> {
        Box::pin(self.open(lane))
    }

    fn learned(&self, tenant: &str, issuer: &[u8; MESSAGE_PUBLIC_KEY_BYTES]) {
        let (home, stop, host) = (self.home.clone(), self.stop.clone(), self.host.clone());
        let (tenant, issuer) = (tenant.to_owned(), Box::new(*issuer));
        self.runtime
            .spawn_blocking(move || home.remember(&stop, &host, &tenant, &issuer));
    }

    fn retire(&self) {
        self.end();
    }
}

impl Drop for FileCarrier {
    fn drop(&mut self) {
        self.end();
    }
}

/// `extra`: an additional lane. The host allows few Files connections, so its
/// refusal is normal there and the transfer goes on with the other lanes.
fn lane_error(error: CloudBrowseError, extra: bool) -> CarrierError {
    match error {
        CloudBrowseError::Offline | CloudBrowseError::Busy | CloudBrowseError::NotShared
            if extra =>
        {
            CarrierError::LaneRefused
        }
        CloudBrowseError::Busy => CarrierError::Busy,
        CloudBrowseError::OnionRequired | CloudBrowseError::Unsupported => {
            CarrierError::Unsupported
        }
        CloudBrowseError::IdentityChanged | CloudBrowseError::InvalidProfile => {
            CarrierError::IdentityChanged
        }
        CloudBrowseError::Revoked | CloudBrowseError::NotShared => CarrierError::Revoked,
        // `Cancelled` is a change of the network here.
        _ => CarrierError::Offline,
    }
}

/// Only `Busy` says that the frame was not processed.
fn frame_error(error: PortError) -> CarrierError {
    match error {
        PortError::Busy(_) => CarrierError::Busy,
        PortError::Denied(_) => CarrierError::Unsupported,
        PortError::Revoked => CarrierError::Revoked,
        _ => CarrierError::Offline,
    }
}

struct FileLane {
    port: RemotePort,
    /// As it was when this connection was opened.
    route: SourceRoute,
    peer: FileEnd,
}

impl FrameLane for FileLane {
    fn peer(&self) -> Option<FileEnd> {
        Some(self.peer.clone())
    }

    fn frame(&self, frame: SealedFileFrame) -> CarrierFuture<'_, SealedFileFrame> {
        Box::pin(async move {
            // Never `Revoked`: after sending, the outcome is unknown.
            let unknown = |_| CarrierError::Offline;
            self.route.require_current(&self.port).map_err(unknown)?;
            let answer = self.port.cloud_files_frame(frame).await;
            self.route.require_current(&self.port).map_err(unknown)?;
            answer.map_err(frame_error)
        })
    }

    /// The host opens one visit per connection, so the connection really ends.
    fn retire(&self) {
        self.port.connection().abort_transport();
    }
}

impl MobileFileSource {
    fn create(
        runtime: Handle,
        route: SourceRoute,
        home: Option<Arc<transfers::FilesHome>>,
        stop: CancellationToken,
    ) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            runtime,
            route,
            scope: next_visit()?,
            stop,
            home,
            client: OnceCell::new(),
        }))
    }

    async fn connected(&self) -> Result<RemotePort> {
        self.route.connect(self.scope, 0, &self.stop).await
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
            CALL_DEADLINE,
            async move {
                let port = source.connected().await?;
                let reply =
                    tokio::time::timeout(DEADLINE, file_request(&port, port.cloud_files(cmd)))
                        .await
                        .map_err(|_| CloudBrowseError::Offline)??;
                source.route.require_current(&port)?;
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

/// For the assistant of the on-device host, which runs on the runtime of another core.
#[cfg(all(unix, feature = "local-host"))]
impl MobileFileSource {
    /// One call over the sealed frames, on the runtime of this source. `stopped` is the answer
    /// if the visit ends after the start; before it nothing was sent.
    pub(crate) async fn host_call<T, W>(
        self: &Arc<Self>,
        stopped: HostError,
        call: impl FnOnce(Arc<HostClient>) -> W + Send + 'static,
    ) -> std::result::Result<T, HostError>
    where
        T: Send + 'static,
        W: Future<Output = std::result::Result<T, HostError>> + Send + 'static,
    {
        if self.stop.is_cancelled() {
            return Err(HostError::Offline);
        }
        let source = self.clone();
        let task = self.runtime.spawn(async move {
            let work = async {
                let client = source
                    .client
                    .get_or_try_init(|| source.new_host_client())
                    .await?
                    .clone();
                call(client).await
            };
            let result = tokio::select! { biased;
                () = source.stop.cancelled() => Err(stopped),
                result = work => result,
            };
            match result {
                // The end of the visit itself broke the connection.
                Err(HostError::Offline) if source.stop.is_cancelled() => Err(stopped),
                result => result,
            }
        });
        AbortOnDropHandle::new(task).await.unwrap_or(Err(stopped))
    }

    /// Runs inside the runtime. Reading the keys may take a moment.
    async fn new_host_client(&self) -> std::result::Result<Arc<HostClient>, HostError> {
        use harw_sealed_files::store::WrapError;

        let home = self.home.clone().ok_or(HostError::Unsupported)?;
        let end = |_| HostError::IdentityChanged;
        let host = self.route.host_end().map_err(end)?;
        let own = self.route.client_end().map_err(end)?;
        let opening = home.clone();
        let keys = tokio::task::spawn_blocking(move || opening.open_keys(true))
            .await
            .map_err(|_| HostError::Protocol)?
            .map_err(|error| match error {
                WrapError::Locked => HostError::Locked,
                WrapError::Lost | WrapError::Failed => HostError::Protocol,
            })?;
        let known = home.known_host(host.clone(), own);
        let carrier = Arc::new(FileCarrier::browsing(self, host, home));
        Ok(Arc::new(HostClient::new(carrier, keys.files(), known)))
    }

    /// Whether the protected route can carry this source now. While the VPN of this app is held,
    /// there is no other way.
    pub(crate) fn protected_route_ready(&self) -> bool {
        #[cfg(feature = "android-vpn")]
        {
            crate::android_vpn_jni::hub_route(&self.route.anchor).is_ok()
        }
        #[cfg(not(feature = "android-vpn"))]
        {
            true
        }
    }

    /// Opens the records of started commands, sealed with the keys of this source. Blocks.
    pub(crate) fn command_store(
        &self,
        dir: &std::path::Path,
    ) -> std::result::Result<
        harw_sealed_files::store::TransferStore,
        harw_sealed_files::store::StoreError,
    > {
        use harw_sealed_files::store::{StoreError, TransferStore, WrapError};

        let home = self
            .home
            .clone()
            .ok_or(StoreError::Wrap(WrapError::Failed))?;
        TransferStore::open(dir, home)
    }
}

#[uniffi::export]
impl MobileFileSource {
    pub fn invalidate(&self) {
        self.stop.cancel();
        self.route.retire(self.scope);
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
                absolute_path: e.absolute_path.filter(|path| plain_absolute_path(path)),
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
                this.source.route.require_current(&this.port)?;
                let block = file_request(
                    &this.port,
                    this.port.cloud_file_chunk(ChunkRequest {
                        ticket: this.ticket.clone(),
                        offset: state.offset,
                    }),
                )
                .await?;
                this.source.route.require_current(&this.port)?;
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

    const ONIONS: [&str; 2] = [
        "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443",
        "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443",
    ];

    /// One of two pinned hosts. Without Tor storage every connection to them
    /// ends as `Offline`.
    pub(super) fn host_profile(
        second: bool,
    ) -> std::result::Result<ServerProfile, crate::MobileError> {
        let seed = [1 + u8::from(second); 32];
        let (owner, _) = crate::identity::restore_identity(&seed, "Host".into())?;
        Ok(ServerProfile {
            version: 1,
            label: "Host".into(),
            endpoint: String::new(),
            server_node_id: owner.node_id,
            server_public_key_hex: owner.public_key_hex,
            onion: Some(ONIONS[usize::from(second)].into()),
            admin_url: None,
            owner_status_hub: None,
        })
    }

    #[test]
    fn lane_errors_keep_their_meaning_and_an_extra_lane_may_be_refused() {
        use CloudBrowseError as Browse;
        for (error, first, extra) in [
            (Browse::Busy, CarrierError::Busy, CarrierError::LaneRefused),
            (
                Browse::Offline,
                CarrierError::Offline,
                CarrierError::LaneRefused,
            ),
            (
                Browse::NotShared,
                CarrierError::Revoked,
                CarrierError::LaneRefused,
            ),
            (
                Browse::Cancelled,
                CarrierError::Offline,
                CarrierError::Offline,
            ),
            (
                Browse::Transfer,
                CarrierError::Offline,
                CarrierError::Offline,
            ),
            (
                Browse::Revoked,
                CarrierError::Revoked,
                CarrierError::Revoked,
            ),
            (
                Browse::OnionRequired,
                CarrierError::Unsupported,
                CarrierError::Unsupported,
            ),
            (
                Browse::Unsupported,
                CarrierError::Unsupported,
                CarrierError::Unsupported,
            ),
            (
                Browse::IdentityChanged,
                CarrierError::IdentityChanged,
                CarrierError::IdentityChanged,
            ),
            (
                Browse::InvalidProfile,
                CarrierError::IdentityChanged,
                CarrierError::IdentityChanged,
            ),
        ] {
            assert_eq!(lane_error(error, false), first, "{error}");
            assert_eq!(lane_error(error, true), extra, "{error}");
        }
    }

    #[test]
    fn only_a_busy_connection_says_that_a_frame_was_not_processed() {
        for (error, expected) in [
            (PortError::Busy(String::new()), CarrierError::Busy),
            (PortError::Denied(String::new()), CarrierError::Unsupported),
            (PortError::Revoked, CarrierError::Revoked),
            (PortError::Transport(String::new()), CarrierError::Offline),
            (PortError::Protocol(String::new()), CarrierError::Offline),
            (PortError::NotFound, CarrierError::Offline),
        ] {
            assert_eq!(frame_error(error), expected);
        }
    }

    #[test]
    fn every_refusal_and_error_of_a_host_has_its_own_value() {
        use CloudBrowseError as Browse;
        for (refusal, expected) in [
            (HostRefusal::NotShared, Browse::NotShared),
            (HostRefusal::Revoked, Browse::Revoked),
            (HostRefusal::NotWritable, Browse::NotWritable),
            (HostRefusal::Changed, Browse::Changed),
            (HostRefusal::Exists, Browse::Exists),
            (HostRefusal::NotEmpty, Browse::NotEmpty),
            (HostRefusal::Reload, Browse::Reload),
            (HostRefusal::Busy, Browse::Busy),
            (HostRefusal::TooLarge, Browse::TooLarge),
            (HostRefusal::NoSpace, Browse::NoSpace),
            (
                HostRefusal::PatchMismatch { line: 7 },
                Browse::PatchMismatch { line: 7 },
            ),
            (
                HostRefusal::CannotKeepAttributes,
                Browse::CannotKeepAttributes,
            ),
            (HostRefusal::HoldsPrivatePath, Browse::HoldsPrivatePath),
            (
                HostRefusal::HiddenContent { count: 3 },
                Browse::HiddenContent { count: 3 },
            ),
            (HostRefusal::NoTrash, Browse::NoTrash),
            (HostRefusal::OutcomeUnknown, Browse::OutcomeUnknown),
            (HostRefusal::Conflict, Browse::Conflict),
            (HostRefusal::Unsupported, Browse::Unsupported),
            (HostRefusal::Unavailable, Browse::Unavailable),
        ] {
            assert_eq!(Browse::from(refusal), expected);
            assert_eq!(Browse::from(HostError::Refused(refusal)), expected);
        }
        for (error, expected) in [
            (HostError::Busy, Browse::Busy),
            (HostError::LaneRefused, Browse::Busy),
            (HostError::Offline, Browse::Offline),
            (HostError::Unanswered, Browse::Unanswered),
            (HostError::Unsupported, Browse::Unsupported),
            (HostError::Revoked, Browse::Revoked),
            (HostError::IdentityChanged, Browse::IdentityChanged),
            (HostError::Locked, Browse::Locked),
            (HostError::VisitRefused, Browse::VisitRefused),
            (HostError::Invalid, Browse::Invalid),
            (HostError::Protocol, Browse::Transfer),
        ] {
            assert_eq!(Browse::from(error), expected);
        }
    }

    /// The assistant is told what an end of the visit means for its call.
    #[cfg(all(unix, feature = "local-host"))]
    #[tokio::test]
    async fn the_end_of_a_visit_leaves_the_outcome_of_a_started_call_open()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use harw_sealed_files::client::KnownHost;
        use harw_sealed_files::keys::{FileKeys, FileRoute};

        struct NoConnection;

        impl FrameCarrier for NoConnection {
            fn lane(&self, _: Lane) -> CarrierFuture<'_, Arc<dyn FrameLane>> {
                Box::pin(async { Err(CarrierError::Offline) })
            }

            fn learned(&self, _: &str, _: &[u8; MESSAGE_PUBLIC_KEY_BYTES]) {}

            fn retire(&self) {}
        }

        let core = MobileCore::new(vec![3; 32], "Phone".into())?;
        for stopped in [HostError::Offline, HostError::Unanswered] {
            let source = core.cloud_file_source(host_profile(false)?, host_profile(true)?)?;
            let route = FileRoute {
                host: source.route.host_end()?,
                client: source.route.client_end()?,
                tenant: None,
            };
            let known = KnownHost {
                route,
                issuer: None,
            };
            let keys = Arc::new(FileKeys::generate().map_err(|_| "no keys")?);
            let client = HostClient::new(Arc::new(NoConnection), keys, known);
            assert!(source.client.set(Arc::new(client)).is_ok());
            let failed = source
                .host_call(stopped, |client| async move { client.open().await })
                .await;
            assert_eq!(failed, Err(HostError::Offline), "nothing was sent");

            let (started, wait) = tokio::sync::oneshot::channel();
            let running = source.clone();
            let call = tokio::spawn(async move {
                running
                    .host_call(stopped, |_| async move {
                        let _ = started.send(());
                        std::future::pending::<std::result::Result<(), HostError>>().await
                    })
                    .await
            });
            wait.await?;
            source.invalidate();
            assert_eq!(call.await?, Err(stopped));
            let late = source.host_call(stopped, |_| async { Ok(()) }).await;
            assert_eq!(late, Err(HostError::Offline));
        }
        Ok(())
    }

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
