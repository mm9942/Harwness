//! Public terminal I/O and application-owned references.

use std::fmt;
use std::sync::Arc;

use harw_session_remote::{ConnectCancellation, rollover::MountedRollover, terminal as remote};

use crate::{ConnectionProfile, NodeContext, RemoteConnectError};

pub use remote::PartialInputReceipt;

/// One pinned node and enrolled identity for opening independent terminal sockets.
#[derive(Clone)]
pub struct TerminalClient {
    context: NodeContext,
    profile: ConnectionProfile,
    managed: Option<Arc<MountedRollover>>,
    scope: Arc<()>,
}

impl TerminalClient {
    pub(crate) fn new(context: NodeContext, profile: ConnectionProfile) -> Self {
        Self {
            context,
            profile,
            managed: None,
            scope: Arc::new(()),
        }
    }

    /// Require the managed Onion route for this client and its terminal operations.
    ///
    /// # Errors
    /// The mount must match the pinned profile and caller. A bound client
    /// requires the same mount for subsequent selections.
    pub fn with_managed_rollover(mut self, owner: Arc<MountedRollover>) -> crate::Result<Self> {
        if !owner.matches_profile(&self.profile.0)
            || !owner.matches_recipient(self.context.rollover_identity())
        {
            return Err(crate::SdkError::from_rollover(crate::RolloverError::Scope));
        }
        if let Some(selected) = &self.managed {
            if !Arc::ptr_eq(selected, &owner) {
                return Err(crate::SdkError::from_rollover(crate::RolloverError::Scope));
            }
        } else {
            self.scope = Arc::new(());
        }
        self.managed = Some(owner);
        Ok(self)
    }

    /// The selected profile's display label.
    #[must_use]
    pub fn label(&self) -> &str {
        self.profile.label()
    }

    /// The node ID this client requires on every handshake.
    #[must_use]
    pub fn node_id(&self) -> &str {
        self.profile.node_id()
    }

    /// Dial a fresh terminal socket using the selected client's retained Tor
    /// context and the exact pin. Successful negotiation requires a terminal
    /// grant and a ready execution profile. This does not start a shell.
    ///
    /// # Errors
    /// Configuration, pinned authentication, transport, or terminal admission failed.
    pub async fn connect(&self) -> crate::Result<TerminalConnection> {
        let cancel = ConnectCancellation::new();
        if self.managed.is_some() {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(240);
            return Box::pin(self.connect_managed_before(deadline, &cancel)).await;
        }
        let connector = self.context.onion_connector().await?;
        let connection = Box::pin(connector.connect_terminal(&self.profile.0, &cancel))
            .await
            .map_err(RemoteConnectError::from_remote)?;
        Ok(self.connection(connection))
    }

    /// Connect through the explicitly mounted owner within the platform's
    /// existing absolute deadline and visit cancellation.
    #[doc(hidden)]
    pub async fn connect_managed_before(
        &self,
        deadline: tokio::time::Instant,
        cancellation: &ConnectCancellation,
    ) -> crate::Result<TerminalConnection> {
        let owner = self
            .managed
            .as_ref()
            .ok_or_else(|| crate::SdkError::from_rollover(crate::RolloverError::Scope))?;
        Box::pin(owner.synchronize_channel_before(deadline, cancellation))
            .await
            .map_err(crate::SdkError::from_rollover)?;
        let connection = Box::pin(owner.connect_monitored_terminal(deadline, cancellation))
            .await
            .map_err(crate::SdkError::from_rollover)?;
        Ok(self.connection(connection))
    }

    /// Internal platform composition. The sealed stream's locator and the
    /// normal SDK pin and enrollment are verified before terminal negotiation.
    #[cfg(feature = "terminal-shared-carrier")]
    #[doc(hidden)]
    pub async fn connect_over(
        &self,
        stream: harw_onion::DialedTerminalOnionStream,
        transport: &harw_node_transport::ClientOptions,
        cancellation: &ConnectCancellation,
    ) -> crate::Result<TerminalConnection> {
        if self.managed.is_some() {
            return Err(crate::SdkError::from_rollover(crate::RolloverError::Scope));
        }
        let (local, verifier) = self.context.shared_carrier_identity();
        let connection = harw_session_remote::connect_terminal_over(
            stream,
            &self.profile.0,
            local,
            verifier,
            transport,
            cancellation,
        )
        .await
        .map_err(RemoteConnectError::from_remote)?;
        Ok(self.connection(connection))
    }

    fn connection(&self, connection: remote::TerminalConnection) -> TerminalConnection {
        TerminalConnection {
            profiles: profiles_from_remote(&connection),
            connection,
            _rollover: self.managed.clone(),
            scope: Arc::clone(&self.scope),
        }
    }

    /// Creates a fresh, single-attempt Open intent for this client.
    /// Keep it to reconcile a lost reply using a subsequent List operation.
    ///
    /// # Errors
    /// The profile ID or dimensions are invalid, or random ID generation failed.
    pub fn prepare_open(
        &self,
        profile: &str,
        size: TerminalSize,
    ) -> Result<TerminalOpenIntent, TerminalError> {
        let intent = remote::OpenIntent::new(profile, size.to_remote())
            .map_err(TerminalError::from_remote)?;
        Ok(TerminalOpenIntent {
            intent,
            scope: Arc::clone(&self.scope),
        })
    }
}

/// Dimensions from 1 through 512 in each direction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalSize {
    /// Number of terminal rows.
    pub rows: u16,
    /// Number of terminal columns.
    pub cols: u16,
}

impl TerminalSize {
    fn to_remote(self) -> remote::TerminalSize {
        remote::TerminalSize {
            rows: self.rows,
            cols: self.cols,
        }
    }
    fn from_remote(size: remote::TerminalSize) -> Self {
        Self {
            rows: size.rows,
            cols: size.cols,
        }
    }
}

/// A server-advertised execution profile and its configured account label.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct TerminalProfile {
    /// ID accepted by an Open operation.
    pub id: String,
    /// Display label of the configured execution account.
    pub account: String,
}

/// Bounds reported by the authenticated terminal service.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct TerminalLimits {
    /// Maximum payload size of an input or output block.
    pub max_block_bytes: u32,
    /// Maximum output bytes retained for a terminal.
    pub output_buffer_bytes: u32,
    /// Grace period for reattaching a detached terminal.
    pub detached_grace_secs: u32,
    /// Idle time limit in seconds.
    pub idle_secs: u32,
    /// Absolute terminal lifetime in seconds.
    pub lifetime_secs: u32,
    /// Maximum live terminals for one enrolled device.
    pub sessions_per_device: u32,
    /// Maximum live terminals on the selected node.
    pub sessions_per_node: u32,
}

/// An opaque terminal identity and one exact attachment generation.
#[derive(Clone, Debug)]
pub struct TerminalRef {
    handle: remote::TerminalHandle,
    scope: Arc<()>,
}

impl TerminalRef {
    /// The server-assigned terminal ID, for presentation and correlation.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.handle.id
    }

    /// The observed attachment generation. A fresh attachment changes it.
    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.handle.epoch
    }
}

impl PartialEq for TerminalRef {
    fn eq(&self, other: &Self) -> bool {
        self.handle == other.handle && Arc::ptr_eq(&self.scope, &other.scope)
    }
}

impl Eq for TerminalRef {}

/// The broker's last observed terminal lifecycle state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalState {
    /// A connection owns the current writer generation.
    Attached,
    /// The server retains the terminal for a limited reattachment period.
    Detached,
    /// Shutdown has started. The final state is pending.
    Closing,
    /// The remote process ended and cleanup was confirmed.
    Exited,
    /// The terminal grant was revoked.
    Revoked,
    /// The broker could no longer keep the terminal live.
    Lost,
}

/// Lifecycle and cursor metadata for one terminal. The snapshot contains no transcript.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct TerminalSnapshot {
    terminal: TerminalRef,
    profile: String,
    open_request_id: String,
    state: TerminalState,
    size: TerminalSize,
    input_offset: u64,
    output_start: u64,
    output_end: u64,
    exit_code: Option<i32>,
    signal: Option<i32>,
}

impl TerminalSnapshot {
    /// Terminal identity and observed attachment generation.
    #[must_use]
    pub const fn terminal(&self) -> &TerminalRef {
        &self.terminal
    }

    /// The server-selected execution profile ID.
    #[must_use]
    pub fn profile(&self) -> &str {
        &self.profile
    }

    /// Opaque receipt identifier assigned by the requesting client.
    #[must_use]
    pub fn open_request_id(&self) -> &str {
        &self.open_request_id
    }

    /// State observed by the server at the time of this snapshot.
    #[must_use]
    pub const fn state(&self) -> TerminalState {
        self.state
    }

    /// PTY dimensions at the time of the snapshot.
    #[must_use]
    pub const fn size(&self) -> TerminalSize {
        self.size
    }

    /// Input bytes confirmed consumed by the PTY.
    #[must_use]
    pub const fn input_offset(&self) -> u64 {
        self.input_offset
    }

    /// The first byte offset still retained by the server.
    #[must_use]
    pub const fn output_start(&self) -> u64 {
        self.output_start
    }

    /// The next byte offset after the output observed by the server.
    #[must_use]
    pub const fn output_end(&self) -> u64 {
        self.output_end
    }

    /// The process's exit status, when applicable.
    #[must_use]
    pub const fn exit_code(&self) -> Option<i32> {
        self.exit_code
    }

    /// The signal that ended the process, when applicable.
    #[must_use]
    pub const fn signal(&self) -> Option<i32> {
        self.signal
    }
}

/// Intent containing a single Open attempt and its reconciliation identity.
#[derive(Debug)]
pub struct TerminalOpenIntent {
    intent: remote::OpenIntent,
    scope: Arc<()>,
}

impl TerminalOpenIntent {
    /// Starts the terminal in this absolute folder on the host. On a host
    /// without [`TerminalConnection::supports_directory`], `begin_open` returns
    /// `Refused(UpdateRequired)` locally and sends nothing.
    ///
    /// # Errors
    /// The folder is not a valid absolute path, or the intent was attempted.
    pub fn with_directory(self, directory: &str) -> Result<Self, TerminalError> {
        let intent = self
            .intent
            .with_directory(directory)
            .map_err(TerminalError::from_remote)?;
        Ok(Self {
            intent,
            scope: self.scope,
        })
    }

    /// The receipt ID to look for in a List reply after an ambiguous attempt.
    #[must_use]
    pub fn request_id(&self) -> &str {
        self.intent.request_id()
    }

    /// Finds a matching receipt from a List operation by the same client.
    /// An absent receipt leaves the attempt unresolved.
    #[must_use]
    pub fn reconcile<'a>(&self, listed: &'a [TerminalSnapshot]) -> Option<&'a TerminalSnapshot> {
        listed.iter().find(|snapshot| {
            Arc::ptr_eq(&self.scope, &snapshot.terminal.scope)
                && self
                    .intent
                    .matches_receipt(&snapshot.open_request_id, &snapshot.profile)
        })
    }
}

/// Output for a terminal renderer. Debug formatting omits terminal bytes.
#[non_exhaustive]
pub struct TerminalOutput {
    /// Starting byte offset in the attachment output stream.
    pub offset: u64,
    /// Terminal bytes for the consumer’s renderer.
    pub bytes: Vec<u8>,
}

impl TerminalOutput {
    /// Constructs a block at the given attachment output offset.
    #[must_use]
    pub fn new(offset: u64, bytes: Vec<u8>) -> Self {
        Self { offset, bytes }
    }
}

impl fmt::Debug for TerminalOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TerminalOutput")
            .field("offset", &self.offset)
            .field("len", &self.bytes.len())
            .finish()
    }
}

/// Replies and asynchronous events on one terminal socket.
#[derive(Debug)]
#[non_exhaustive]
pub enum TerminalEvent {
    /// Recent receipts visible to this enrolled device.
    Listed(Vec<TerminalSnapshot>),
    /// A new terminal is attached to this socket.
    Opened(TerminalSnapshot),
    /// A prior open receipt was returned. This socket did not attach.
    OpenReceipt(TerminalSnapshot),
    /// This socket owns the fresh attachment generation.
    Attached(TerminalSnapshot),
    /// The PTY accepted the requested dimensions.
    Resized(TerminalSize),
    /// The PTY definitively refused these dimensions and kept the old size.
    ResizeRefused(TerminalSize),
    /// This socket released its writer.
    Detached(TerminalSnapshot),
    /// A reply to a Status or Close operation on an administrative socket.
    Status(TerminalSnapshot),
    /// An unsolicited final state for the socket’s current attachment.
    State(TerminalSnapshot),
    /// Bytes emitted by the remote terminal.
    Output(TerminalOutput),
    /// Some earlier output is no longer retained.
    OutputGap {
        /// First missing byte.
        from: u64,
        /// First offset after the gap.
        to: u64,
    },
    /// The kernel accepted some or all of the outstanding input block.
    InputConsumed {
        /// Next input offset confirmed by the server.
        offset: u64,
        /// Confirmed prefix length from the outstanding block.
        bytes: usize,
    },
    /// The peer refused the outstanding operation.
    Refused(TerminalRefusal),
}

/// Refusal from the selected terminal capability.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalRefusal {
    /// The terminal grant does not allow the operation.
    Denied,
    /// The needed terminal service was unavailable.
    Unavailable,
    /// The server rejected the request or its arguments.
    Invalid,
    /// A terminal or server resource is already occupied.
    Busy,
    /// The exact attachment generation is no longer current.
    Stale,
    /// The terminal reference could not be resolved.
    NotFound,
    /// The PTY accepted no bytes from the submitted input block.
    Backpressure,
    /// The chosen start folder is missing or was refused. Nothing was started.
    DirectoryUnavailable,
    /// The terminal service on the host needs an update. Nothing was started.
    UpdateRequired,
}

impl TerminalRefusal {
    fn from_remote(code: remote::Refusal) -> Self {
        match code {
            remote::Refusal::Denied => Self::Denied,
            remote::Refusal::Unavailable => Self::Unavailable,
            remote::Refusal::Invalid => Self::Invalid,
            remote::Refusal::Busy => Self::Busy,
            remote::Refusal::Stale => Self::Stale,
            remote::Refusal::NotFound => Self::NotFound,
            remote::Refusal::Backpressure => Self::Backpressure,
            remote::Refusal::DirectoryUnavailable => Self::DirectoryUnavailable,
            remote::Refusal::UpdateRequired => Self::UpdateRequired,
        }
    }
}

/// Why a terminal socket stopped. This alone does not confirm a pending outcome.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalDisconnect {
    /// The transport disconnected.
    Transport,
    /// An operation exceeded its reply deadline.
    Timeout,
    /// The peer returned an invalid or unexpected frame.
    Protocol,
    /// The terminal grant was refused or revoked.
    Denied,
    /// The service could not confirm the result.
    Unavailable,
    /// The connection reached its planned age or traffic limit.
    Renewal,
}

impl TerminalDisconnect {
    fn from_remote(reason: remote::Disconnect) -> Self {
        match reason {
            remote::Disconnect::Transport => Self::Transport,
            remote::Disconnect::Timeout => Self::Timeout,
            remote::Disconnect::Denied => Self::Denied,
            remote::Disconnect::Unavailable => Self::Unavailable,
            remote::Disconnect::Renewal => Self::Renewal,
            _ => Self::Protocol,
        }
    }
}

/// A terminal argument, scope, submission or transport error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalError {
    /// An argument is invalid, or the Open intent was already attempted.
    Invalid,
    /// An earlier operation is still awaiting a reply.
    Pending,
    /// The operation requires a different attachment state.
    Attachment,
    /// The reference or intent belongs to a different originating client.
    ForeignSource,
    /// The platform could not generate a fresh Open request identifier.
    Random,
    /// The requested operation was refused.
    Refused(TerminalRefusal),
    /// The terminal socket ended.
    Disconnected(TerminalDisconnect),
    /// The pending operation might have taken effect. Never replay input.
    OutcomeUnknown(TerminalDisconnect),
}

impl fmt::Display for TerminalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid => f.write_str("invalid terminal arguments"),
            Self::Pending => f.write_str("terminal operation already pending"),
            Self::Attachment => {
                f.write_str("terminal operation is not valid in the current attachment state")
            }
            Self::ForeignSource => f.write_str("terminal reference belongs to a different client"),
            Self::Random => f.write_str("could not generate a terminal open request ID"),
            Self::Refused(reason) => write!(f, "terminal request refused ({reason:?})"),
            Self::Disconnected(reason) => write!(f, "terminal connection ended ({reason:?})"),
            Self::OutcomeUnknown(reason) => {
                write!(f, "terminal operation outcome is unknown ({reason:?})")
            }
        }
    }
}

impl std::error::Error for TerminalError {}

impl TerminalError {
    fn from_remote(error: remote::TerminalError) -> Self {
        match error {
            remote::TerminalError::Invalid => Self::Invalid,
            remote::TerminalError::Pending => Self::Pending,
            remote::TerminalError::Attachment => Self::Attachment,
            remote::TerminalError::Random => Self::Random,
            remote::TerminalError::Refused(code) => {
                Self::Refused(TerminalRefusal::from_remote(code))
            }
            remote::TerminalError::Disconnected(reason) => {
                Self::Disconnected(TerminalDisconnect::from_remote(reason))
            }
            remote::TerminalError::OutcomeUnknown(reason) => {
                Self::OutcomeUnknown(TerminalDisconnect::from_remote(reason))
            }
            _ => Self::Disconnected(TerminalDisconnect::Protocol),
        }
    }
}

/// Prepares the successor of one attached terminal connection, see
/// [`TerminalConnection::renew_with`]. It stays valid across handovers.
pub struct TerminalRenewal {
    renewal: remote::TerminalRenewal,
}

impl TerminalRenewal {
    /// Resolves once a checked successor is ready for
    /// [`TerminalConnection::hand_over`], and stays pending while one waits.
    /// Run it in `select!` next to `next_event`. It is cancel-safe. A failed
    /// attempt backs off while the old connection stays in service.
    pub async fn prepare(&mut self) {
        self.renewal.prepare().await;
    }

    /// Whether a checked successor waits for its handover.
    #[must_use]
    pub fn is_prepared(&self) -> bool {
        self.renewal.is_prepared()
    }
}

/// One authenticated socket for a terminal client. Keep calling `next_event`
/// to receive control replies, output and lifecycle events. One operation,
/// including an input block, may await a reply at a time.
pub struct TerminalConnection {
    connection: remote::TerminalConnection,
    _rollover: Option<Arc<MountedRollover>>,
    scope: Arc<()>,
    profiles: Vec<TerminalProfile>,
}

impl TerminalConnection {
    /// Node authenticated by the pinned handshake.
    #[must_use]
    pub fn node_id(&self) -> &str {
        self.connection.authenticated_node().as_str()
    }

    /// Profiles observed during grant-aware readiness negotiation.
    #[must_use]
    pub fn profiles(&self) -> &[TerminalProfile] {
        &self.profiles
    }

    /// Service limits observed during readiness negotiation.
    #[must_use]
    pub fn limits(&self) -> TerminalLimits {
        let limits = self.connection.limits();
        TerminalLimits {
            max_block_bytes: limits.max_block_bytes,
            output_buffer_bytes: limits.output_buffer_bytes,
            detached_grace_secs: limits.detached_grace_secs,
            idle_secs: limits.idle_secs,
            lifetime_secs: limits.lifetime_secs,
            sessions_per_device: limits.sessions_per_device,
            sessions_per_node: limits.sessions_per_node,
        }
    }

    /// Whether this host can start a terminal in a chosen folder.
    #[must_use]
    pub fn supports_directory(&self) -> bool {
        self.connection.supports_directory()
    }

    /// Lists bounded receipts visible to the enrolled identity.
    pub async fn begin_list(&mut self) -> Result<(), TerminalError> {
        Ok(self
            .connection
            .begin_list()
            .await
            .map_err(TerminalError::from_remote)?)
    }

    /// Attempts the single Open operation described by the intent.
    pub async fn begin_open(
        &mut self,
        intent: &mut TerminalOpenIntent,
    ) -> Result<(), TerminalError> {
        self.require_scope(&intent.scope)?;
        Ok(self
            .connection
            .begin_open(&mut intent.intent)
            .await
            .map_err(TerminalError::from_remote)?)
    }

    /// Attaches using the exact observed generation. Pass the next rendered
    /// output offset to resume. Older output can produce an explicit gap event.
    pub async fn begin_attach(
        &mut self,
        terminal: &TerminalRef,
        output_offset: u64,
    ) -> Result<(), TerminalError> {
        self.require_scope(&terminal.scope)?;
        Ok(self
            .connection
            .begin_attach(&terminal.handle, output_offset)
            .await
            .map_err(TerminalError::from_remote)?)
    }

    /// Resizes the current writer's terminal.
    pub async fn begin_resize(&mut self, size: TerminalSize) -> Result<(), TerminalError> {
        Ok(self
            .connection
            .begin_resize(size.to_remote())
            .await
            .map_err(TerminalError::from_remote)?)
    }

    /// Whether this terminal, since v2, can resize before pending short input
    /// is acknowledged.
    #[must_use]
    pub fn can_send_immediate_resize(&self) -> bool {
        self.connection.can_send_immediate_resize()
    }

    /// Queues a resize in order behind the outstanding short input.
    pub async fn send_immediate_resize(&mut self, size: TerminalSize) -> Result<(), TerminalError> {
        self.connection
            .send_immediate_resize(size.to_remote())
            .await
            .map_err(TerminalError::from_remote)
    }

    /// Detaches the current writer and leaves the server-owned job to its grace period.
    pub async fn begin_detach(&mut self) -> Result<(), TerminalError> {
        Ok(self
            .connection
            .begin_detach()
            .await
            .map_err(TerminalError::from_remote)?)
    }

    /// Requests closure of an exact generation from an unattached socket.
    /// The reply may report `Closing` until the server confirms cleanup.
    pub async fn begin_close(&mut self, terminal: &TerminalRef) -> Result<(), TerminalError> {
        self.require_scope(&terminal.scope)?;
        Ok(self
            .connection
            .begin_close(&terminal.handle)
            .await
            .map_err(TerminalError::from_remote)?)
    }

    /// Checks the current state from an unattached socket. An older generation
    /// can be used to discover the current generation.
    pub async fn begin_status(&mut self, terminal: &TerminalRef) -> Result<(), TerminalError> {
        self.require_scope(&terminal.scope)?;
        Ok(self
            .connection
            .begin_status(&terminal.handle)
            .await
            .map_err(TerminalError::from_remote)?)
    }

    /// Sends fresh terminal input. `InputConsumed` establishes only its
    /// reported prefix. Discard all unacknowledged bytes after transport loss.
    pub async fn send_input(&mut self, bytes: &[u8]) -> Result<(), TerminalError> {
        Ok(self
            .connection
            .send_input(bytes)
            .await
            .map_err(TerminalError::from_remote)?)
    }

    /// Whether a short input block can be sent before earlier receipts arrive.
    pub fn can_send_immediate_input(&self, len: usize) -> bool {
        self.connection.can_send_immediate_input(len)
    }

    /// The last verified prefix if a partial receipt stopped an input burst.
    #[must_use]
    pub fn partial_input_receipt(&self) -> Option<PartialInputReceipt> {
        self.connection.partial_input_receipt()
    }

    /// Sends short keyboard input without waiting for earlier receipts.
    /// Treat transport loss or a broken input sequence as an unknown outcome.
    pub async fn send_immediate_input(&mut self, bytes: &[u8]) -> Result<(), TerminalError> {
        self.connection
            .send_immediate_input(bytes)
            .await
            .map_err(TerminalError::from_remote)
    }

    /// Whether this socket currently owns a terminal attachment. It can be
    /// false while the final events still wait in `next_event`.
    #[must_use]
    pub fn is_attached(&self) -> bool {
        self.connection.output_offset().is_some()
    }

    /// Makes the caller the owner of this attachment's planned renewal. From
    /// now on the connection also ends at its hard age or traffic limit with
    /// [`TerminalDisconnect::Renewal`], so drive the returned value next to
    /// `next_event`. After an attach to another terminal, call this again.
    ///
    /// `dial` opens a fresh connection with the ordinary pin, enrollment and
    /// grant checks, usually by cloning the original [`TerminalClient`] into
    /// the closure and calling its `connect`. A connection from a different
    /// client counts as a failed attempt.
    ///
    /// ```ignore
    /// let dialer = client.clone();
    /// let mut renewal = connection.renew_with(move || {
    ///     let client = dialer.clone();
    ///     async move { client.connect().await }
    /// })?;
    /// ```
    ///
    /// # Errors
    /// Nothing is attached, or the attached profile was not offered here.
    pub fn renew_with<F, Fut, E>(&mut self, mut dial: F) -> Result<TerminalRenewal, TerminalError>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<TerminalConnection, E>> + Send + 'static,
        E: 'static,
    {
        let scope = Arc::clone(&self.scope);
        let renewal = self
            .connection
            .renew_with(move || {
                let connecting = dial();
                let scope = Arc::clone(&scope);
                async move {
                    match connecting.await {
                        // An equal scope also means the same managed route owner.
                        Ok(next) if Arc::ptr_eq(&next.scope, &scope) => Ok(next.connection),
                        _ => Err(()),
                    }
                }
            })
            .map_err(TerminalError::from_remote)?;
        Ok(TerminalRenewal { renewal })
    }

    /// Moves the attachment to the prepared successor. `Some` carries the new
    /// attachment generation, and this value then drives the new socket.
    /// References from the same client stay valid. `None` means that nothing
    /// moved: keep driving as before, but read events first if `is_attached`
    /// is false, because the terminal ended and `next_event` reports it. Drop
    /// this connection after a final `State` event.
    ///
    /// Await it to its end, outside `select!`, and hold new input until it
    /// returns. Input, resize, open and close are never repeated. Output that
    /// arrived during the handover comes once from `next_event`.
    ///
    /// # Errors
    /// This connection has ended. The terminal normally stays detached on its
    /// host for its grace period, but the client has not confirmed that. A
    /// Status operation on a fresh connection finds the current generation.
    pub async fn hand_over(
        &mut self,
        renewal: &mut TerminalRenewal,
    ) -> Result<Option<TerminalSnapshot>, TerminalError> {
        let moved = self
            .connection
            .hand_over(&mut renewal.renewal)
            .await
            .map_err(TerminalError::from_remote)?;
        let Some(snapshot) = moved else {
            return Ok(None);
        };
        self.profiles = profiles_from_remote(&self.connection);
        Ok(Some(snapshot_from_remote(snapshot, &self.scope)))
    }

    /// Reads the next reply or terminal event. A pending read can be cancelled.
    pub async fn next_event(&mut self) -> Result<TerminalEvent, TerminalError> {
        let event = self
            .connection
            .next_event()
            .await
            .map_err(TerminalError::from_remote)?;
        let snapshot = |snapshot| snapshot_from_remote(snapshot, &self.scope);
        Ok(match event {
            remote::TerminalEvent::Listed(sessions) => {
                TerminalEvent::Listed(sessions.into_iter().map(snapshot).collect())
            }
            remote::TerminalEvent::Opened(session) => TerminalEvent::Opened(snapshot(session)),
            remote::TerminalEvent::OpenReceipt(session) => {
                TerminalEvent::OpenReceipt(snapshot(session))
            }
            remote::TerminalEvent::Attached(session) => TerminalEvent::Attached(snapshot(session)),
            remote::TerminalEvent::Resized(size) => {
                TerminalEvent::Resized(TerminalSize::from_remote(size))
            }
            remote::TerminalEvent::ResizeRefused(size) => {
                TerminalEvent::ResizeRefused(TerminalSize::from_remote(size))
            }
            remote::TerminalEvent::Detached(session) => TerminalEvent::Detached(snapshot(session)),
            remote::TerminalEvent::Status(session) => TerminalEvent::Status(snapshot(session)),
            remote::TerminalEvent::State(session) => TerminalEvent::State(snapshot(session)),
            remote::TerminalEvent::Output(block) => {
                TerminalEvent::Output(TerminalOutput::new(block.offset, block.bytes))
            }
            remote::TerminalEvent::OutputGap { from, to } => TerminalEvent::OutputGap { from, to },
            remote::TerminalEvent::InputConsumed { offset, bytes } => {
                TerminalEvent::InputConsumed { offset, bytes }
            }
            remote::TerminalEvent::Refused(code) => {
                TerminalEvent::Refused(TerminalRefusal::from_remote(code))
            }
            _ => return Err(TerminalError::Disconnected(TerminalDisconnect::Protocol)),
        })
    }

    fn require_scope(&self, scope: &Arc<()>) -> Result<(), TerminalError> {
        if !Arc::ptr_eq(&self.scope, scope) {
            return Err(TerminalError::ForeignSource);
        }
        Ok(())
    }
}

fn profiles_from_remote(connection: &remote::TerminalConnection) -> Vec<TerminalProfile> {
    connection
        .profiles()
        .iter()
        .map(|profile| TerminalProfile {
            id: profile.id.clone(),
            account: profile.account.clone(),
        })
        .collect()
}

fn snapshot_from_remote(snapshot: remote::TerminalSnapshot, scope: &Arc<()>) -> TerminalSnapshot {
    TerminalSnapshot {
        terminal: TerminalRef {
            handle: snapshot.handle,
            scope: Arc::clone(scope),
        },
        profile: snapshot.profile,
        open_request_id: snapshot.open_request_id,
        state: match snapshot.state {
            remote::TerminalState::Attached => TerminalState::Attached,
            remote::TerminalState::Detached => TerminalState::Detached,
            remote::TerminalState::Closing => TerminalState::Closing,
            remote::TerminalState::Exited => TerminalState::Exited,
            remote::TerminalState::Revoked => TerminalState::Revoked,
            remote::TerminalState::Lost => TerminalState::Lost,
        },
        size: TerminalSize::from_remote(snapshot.size),
        input_offset: snapshot.input_offset,
        output_start: snapshot.output_start,
        output_end: snapshot.output_end,
        exit_code: snapshot.exit_code,
        signal: snapshot.signal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BoxFuture, NodeCredentials, NodeSigner, RemoteConnectErrorKind, SdkError, SigningError,
    };

    const ONION: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443";

    struct OfflineSigner;

    impl NodeSigner for OfflineSigner {
        fn sign<'a>(
            &'a self,
            _: &'a str,
            _: &'a [u8],
        ) -> BoxFuture<'a, Result<Vec<u8>, SigningError>> {
            Box::pin(async { Err(SigningError) })
        }
    }

    fn profile(
        key_byte: &str,
        onion: Option<&str>,
    ) -> Result<ConnectionProfile, crate::ProfileError> {
        ConnectionProfile::from_json(
            &serde_json::json!({
                "version": 1,
                "label": "lab",
                "server_node_id": "lab-node",
                "server_public_key_hex": key_byte.repeat(1952),
                "endpoint": "127.0.0.1:1000",
                "onion": onion,
            })
            .to_string(),
        )
    }

    #[tokio::test]
    async fn managed_terminal_entry_requires_an_explicit_owner_before_dial()
    -> Result<(), Box<dyn std::error::Error>> {
        let pinned = profile("11", Some(ONION))?;
        let context = NodeContext::new(
            NodeCredentials::new("device", vec![3; 1952], OfflineSigner)?,
            std::slice::from_ref(&pinned),
        )?;
        let result = context
            .terminal(&pinned)?
            .connect_managed_before(
                tokio::time::Instant::now() + std::time::Duration::from_secs(3),
                &ConnectCancellation::new(),
            )
            .await;
        assert!(matches!(
            result,
            Err(SdkError::Rollover(crate::RolloverFailure::Scope))
        ));
        Ok(())
    }

    #[test]
    fn direct_only_profiles_and_mismatched_onion_pins_are_refused_before_dial()
    -> Result<(), Box<dyn std::error::Error>> {
        let pinned = profile("11", Some(ONION))?;
        let direct = profile("11", None)?;
        let mismatch = profile("22", Some(ONION))?;
        let context = NodeContext::new(
            NodeCredentials::new("device", vec![3; 1952], OfflineSigner)?,
            &[pinned],
        )?;
        assert!(
            matches!(context.terminal(&direct), Err(SdkError::RemoteConnect(error)) if error.kind() == RemoteConnectErrorKind::MissingRoute)
        );
        assert!(
            matches!(context.terminal(&mismatch), Err(SdkError::RemoteConnect(error)) if error.kind() == RemoteConnectErrorKind::PinMismatch)
        );
        Ok(())
    }

    #[test]
    fn identical_terminal_ids_from_separate_clients_have_distinct_reference_scopes()
    -> Result<(), Box<dyn std::error::Error>> {
        let pinned = profile("11", Some(ONION))?;
        let context = NodeContext::new(
            NodeCredentials::new("device", vec![3; 1952], OfflineSigner)?,
            std::slice::from_ref(&pinned),
        )?;
        let client = context.terminal(&pinned)?;
        let new_client = context.terminal(&pinned)?;
        let reference = |owner: &TerminalClient| TerminalRef {
            handle: remote::TerminalHandle {
                id: "11111111111111111111111111111111".into(),
                epoch: 2,
            },
            scope: Arc::clone(&owner.scope),
        };
        assert_eq!(reference(&client), reference(&client.clone()));
        assert_ne!(reference(&client), reference(&new_client));
        Ok(())
    }

    #[test]
    fn a_start_folder_keeps_the_request_id_and_must_be_absolute()
    -> Result<(), Box<dyn std::error::Error>> {
        let pinned = profile("11", Some(ONION))?;
        let context = NodeContext::new(
            NodeCredentials::new("device", vec![3; 1952], OfflineSigner)?,
            std::slice::from_ref(&pinned),
        )?;
        let client = context.terminal(&pinned)?;
        let size = TerminalSize { rows: 24, cols: 80 };
        let intent = client.prepare_open("ops", size)?;
        let request_id = intent.request_id().to_owned();
        let intent = intent.with_directory("/srv/project")?;
        assert_eq!(intent.request_id(), request_id);
        assert!(Arc::ptr_eq(&intent.scope, &client.scope));
        assert!(matches!(
            intent.with_directory("srv/project"),
            Err(TerminalError::Invalid)
        ));
        Ok(())
    }

    #[test]
    fn start_folder_refusals_keep_their_own_reason() {
        for (code, expected) in [
            (
                remote::Refusal::DirectoryUnavailable,
                TerminalRefusal::DirectoryUnavailable,
            ),
            (
                remote::Refusal::UpdateRequired,
                TerminalRefusal::UpdateRequired,
            ),
        ] {
            assert_eq!(
                TerminalError::from_remote(remote::TerminalError::Refused(code)),
                TerminalError::Refused(expected)
            );
        }
    }

    #[test]
    fn a_planned_limit_is_not_reported_as_an_invalid_frame() {
        let map = TerminalError::from_remote;
        assert_eq!(
            map(remote::TerminalError::Disconnected(
                remote::Disconnect::Renewal
            )),
            TerminalError::Disconnected(TerminalDisconnect::Renewal)
        );
        assert_eq!(
            map(remote::TerminalError::OutcomeUnknown(
                remote::Disconnect::Renewal
            )),
            TerminalError::OutcomeUnknown(TerminalDisconnect::Renewal)
        );
        assert_eq!(
            map(remote::TerminalError::Disconnected(
                remote::Disconnect::Protocol
            )),
            TerminalError::Disconnected(TerminalDisconnect::Protocol)
        );
    }

    #[test]
    fn output_debug_omits_the_bytes() {
        let block = TerminalOutput {
            offset: 8,
            bytes: b"session-data".to_vec(),
        };
        let debug = format!("{:?}", TerminalEvent::Output(block));
        assert!(debug.contains("len: 12"));
        assert!(!debug.contains("session-data") && !debug.contains("115, 101"));
    }
}
