//! Public entry point for human commands on a pinned Onion node: fixed profiles
//! and, where the operator enabled them, shell expression profiles.

use std::fmt;
use std::sync::Arc;

use harw_session_remote::{
    ConnectCancellation, operator_command as remote, rollover::MountedRollover,
};
use harw_types::NodeId;

#[cfg(all(unix, feature = "cloud-files"))]
use crate::SealedFilesHome;
use crate::{
    ConnectionProfile, NodeContext, RemoteConnectError, RemoteConnectErrorKind, RemoteConnectStage,
    SdkError,
};

mod receipt;
#[cfg(all(unix, feature = "cloud-files"))]
mod sealed;
pub use receipt::OperatorCommandReceipt;
pub(crate) use receipt::ReceiptSource;

/// One pinned node and enrolled human identity for independently granted commands.
#[derive(Clone)]
pub struct OperatorCommandClient {
    context: NodeContext,
    profile: ConnectionProfile,
    managed: Option<Arc<MountedRollover>>,
    scope: Arc<ReceiptSource>,
    /// Without it every command takes the direct route.
    #[cfg(all(unix, feature = "cloud-files"))]
    sealed: Option<Arc<SealedFilesHome>>,
}

impl OperatorCommandClient {
    pub(crate) fn new(
        context: NodeContext,
        profile: ConnectionProfile,
        source: ReceiptSource,
    ) -> Self {
        Self {
            context,
            profile,
            managed: None,
            scope: Arc::new(source),
            #[cfg(all(unix, feature = "cloud-files"))]
            sealed: None,
        }
    }

    /// Run commands over the sealed Cloud Files route wherever the host offers
    /// it. The rights stay those of the host's own command grants.
    ///
    /// With it, prepare every intent on the connection
    /// ([`OperatorCommandConnection::prepare`]) and open the connection for a
    /// saved receipt with [`Self::connect_receipt`]. [`Self::prepare`] always
    /// means the direct route.
    #[cfg(all(unix, feature = "cloud-files"))]
    #[must_use]
    pub fn with_sealed_files(mut self, home: Arc<SealedFilesHome>) -> Self {
        self.sealed = Some(home);
        self
    }

    /// Select an explicitly enrolled rollover owner for this exact remote and caller.
    #[doc(hidden)]
    pub fn with_managed_rollover(mut self, owner: Arc<MountedRollover>) -> crate::Result<Self> {
        if !owner.matches_profile(&self.profile.0)
            || !owner.matches_recipient(self.context.rollover_identity())
            || self
                .managed
                .as_ref()
                .is_some_and(|current| !Arc::ptr_eq(current, &owner))
        {
            return Err(crate::SdkError::from_rollover(crate::RolloverError::Scope));
        }
        if self.managed.is_none() {
            self.scope = Arc::new(
                (*self.scope)
                    .clone()
                    .with_enrollment(owner.enrollment_digest()),
            );
        }
        self.managed = Some(owner);
        Ok(self)
    }

    /// The exact node selected for all commands through this client.
    #[must_use]
    pub fn node_id(&self) -> &str {
        self.profile.node_id()
    }

    /// Caller-provided display label of the selected connection profile.
    #[must_use]
    pub fn label(&self) -> &str {
        self.profile.label()
    }

    /// Verify that a saved receipt belongs to this selected node and enrolled caller.
    /// Applications can check this before opening a connection.
    pub fn validate_receipt(
        &self,
        receipt: &OperatorCommandReceipt,
    ) -> Result<(), OperatorCommandError> {
        receipt.require_source(&self.scope)
    }

    /// Connect to the independently granted command capability on a dedicated circuit.
    /// A connection performs one submit, status, or cancel operation.
    ///
    /// With sealed files the host is first asked whether it offers commands over
    /// the sealed route. Only a clear no leads to the direct route.
    pub async fn connect(&self) -> crate::Result<OperatorCommandConnection> {
        #[cfg(all(unix, feature = "cloud-files"))]
        if let Some(home) = &self.sealed {
            let (client, guard) = self.sealed_visit(home)?;
            if let Some(connection) = Box::pin(self.sealed_offer(client, guard))
                .await
                .map_err(connect_error)?
            {
                return Ok(connection);
            }
        }
        self.connect_direct().await
    }

    /// Connect for the status or cancellation of a saved receipt. The route
    /// comes only from the receipt: a sealed one is never looked up over the
    /// direct route, nor the reverse.
    ///
    /// # Errors
    /// A foreign receipt is refused before a connection. A sealed receipt also
    /// needs a client with sealed files and a host that still offers them.
    pub async fn connect_receipt(
        &self,
        receipt: &OperatorCommandReceipt,
    ) -> crate::Result<OperatorCommandConnection> {
        self.validate_receipt(receipt).map_err(connect_error)?;
        if !receipt.is_sealed() {
            return self.connect_direct().await;
        }
        #[cfg(all(unix, feature = "cloud-files"))]
        if let Some(home) = &self.sealed {
            let (client, guard) = self.sealed_visit(home)?;
            return Box::pin(self.sealed_for_receipt(client, guard, receipt))
                .await
                .map_err(connect_error);
        }
        Err(SdkError::RemoteConnect(RemoteConnectError::new(
            RemoteConnectStage::Configuration,
            RemoteConnectErrorKind::UnsupportedRoute,
        )))
    }

    async fn connect_direct(&self) -> crate::Result<OperatorCommandConnection> {
        let cancellation = ConnectCancellation::new();
        if self.managed.is_some() {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
            return Box::pin(self.connect_managed_before(deadline, &cancellation)).await;
        }
        let connector = self.context.onion_connector().await?;
        let connection =
            Box::pin(connector.connect_operator_command(&self.profile.0, &cancellation))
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
    ) -> crate::Result<OperatorCommandConnection> {
        let owner = self
            .managed
            .as_ref()
            .ok_or_else(|| crate::SdkError::from_rollover(crate::RolloverError::Scope))?;
        Box::pin(owner.synchronize_channel_before(deadline, cancellation))
            .await
            .map_err(crate::SdkError::from_rollover)?;
        let connection = Box::pin(owner.connect_monitored_operator_command(deadline, cancellation))
            .await
            .map_err(crate::SdkError::from_rollover)?;
        Ok(self.connection(connection))
    }

    /// Internal platform composition using a command-isolated stream from the
    /// platform's existing Tor owner. The stream still passes locator matching,
    /// pinned mutual authentication and command negotiation.
    #[cfg(feature = "operator-command-shared-carrier")]
    #[doc(hidden)]
    pub async fn connect_over(
        &self,
        stream: harw_onion::DialedOperatorCommandOnionStream,
        transport: &harw_node_transport::ClientOptions,
        cancellation: &ConnectCancellation,
    ) -> crate::Result<OperatorCommandConnection> {
        if self.managed.is_some() {
            return Err(crate::SdkError::from_rollover(crate::RolloverError::Scope));
        }
        let (local, verifier) = self.context.shared_carrier_identity();
        let connection = harw_session_remote::connect_operator_command_over(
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

    fn connection(&self, connection: remote::Connection) -> OperatorCommandConnection {
        let profiles = connection.profiles().to_vec();
        let expression_profiles = connection.expression_profiles().to_vec();
        self.connected(
            Route::Direct(Box::new(connection)),
            profiles,
            expression_profiles,
        )
    }

    fn connected(
        &self,
        route: Route,
        profiles: Vec<remote::ProfileInfo>,
        expression_profiles: Vec<remote::ExpressionProfile>,
    ) -> OperatorCommandConnection {
        OperatorCommandConnection {
            route,
            _rollover: self.managed.clone(),
            profiles: profiles
                .into_iter()
                .map(OperatorCommandProfile::from_remote)
                .collect(),
            expression_profiles: expression_profiles
                .into_iter()
                .map(OperatorCommandExpressionProfile::from_remote)
                .collect(),
            scope: Arc::clone(&self.scope),
        }
    }

    /// Create a single-use command intent for the direct route. Save its receipt
    /// before submitting.
    /// The configured selector and exact full argument vector must match a granted profile.
    pub fn prepare(
        &self,
        profile: &str,
        cwd: &str,
        argv: Vec<String>,
    ) -> Result<OperatorCommandIntent, OperatorCommandError> {
        OperatorCommandIntent::fixed(self.profile.0.node_id(), &self.scope, profile, cwd, argv)
    }

    /// Create a single-use intent for one shell expression over the direct
    /// route. Save its receipt before submitting.
    ///
    /// Show the human the full expression, node, account and profile and get
    /// their confirmation before calling this. The intent binds exactly these
    /// values. Never offer this operation to an agent.
    pub fn prepare_expression(
        &self,
        profile: &OperatorCommandExpressionProfile,
        cwd: &str,
        expression: &str,
    ) -> Result<OperatorCommandIntent, OperatorCommandError> {
        OperatorCommandIntent::expression(
            self.profile.0.node_id(),
            &self.scope,
            profile,
            cwd,
            expression,
        )
    }
}

/// Why no connection for commands was made. Nothing was submitted.
fn connect_error(error: OperatorCommandError) -> SdkError {
    let (stage, kind) = match error {
        OperatorCommandError::ForeignSource => (
            RemoteConnectStage::Trust,
            RemoteConnectErrorKind::PinMismatch,
        ),
        OperatorCommandError::Protocol => (
            RemoteConnectStage::OperatorCommandHello,
            RemoteConnectErrorKind::Protocol,
        ),
        _ => (
            RemoteConnectStage::OperatorCommandHello,
            RemoteConnectErrorKind::Unavailable,
        ),
    };
    SdkError::RemoteConnect(RemoteConnectError::new(stage, kind))
}

/// A currently available execution profile. The cwd value is a selector for
/// an isolated working directory at the destination.
#[derive(Clone, Eq, PartialEq)]
#[non_exhaustive]
pub struct OperatorCommandProfile {
    /// Execution profile ID to pass to `OperatorCommandClient::prepare`.
    pub id: String,
    /// Display name of the destination account configured for this profile.
    pub account: String,
    /// Configured workspace selector for the destination working directory.
    pub cwd: String,
    /// Exact permitted argument vector, including the executable in its first slot.
    pub argv: Vec<String>,
}

impl fmt::Debug for OperatorCommandProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OperatorCommandProfile")
            .field("id", &self.id)
            .field("account", &self.account)
            .field("cwd", &self.cwd)
            .field("argc", &self.argv.len())
            .finish()
    }
}

impl OperatorCommandProfile {
    fn from_remote(info: remote::ProfileInfo) -> Self {
        Self {
            id: info.id,
            account: info.account,
            cwd: info.cwd,
            argv: info.argv,
        }
    }
}

/// A currently available profile for shell expressions. It exists only where
/// the operator of the node enabled it, under a grant of its own.
#[derive(Clone, Eq, PartialEq)]
#[non_exhaustive]
pub struct OperatorCommandExpressionProfile {
    /// Execution profile ID.
    pub id: String,
    /// Display name of the destination account configured for this profile.
    pub account: String,
    /// Working directory selectors to choose from. For an isolated account each
    /// one starts a fresh private workspace. An Owner root profile offers only
    /// `/root`.
    pub cwds: Vec<String>,
    /// Fixed interpreter arguments that end in `-c`. The expression is passed
    /// as one further argument after them.
    pub interpreter: Vec<String>,
}

impl fmt::Debug for OperatorCommandExpressionProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OperatorCommandExpressionProfile")
            .field("id", &self.id)
            .field("account", &self.account)
            .field("cwds", &self.cwds)
            .field("argc", &self.interpreter.len())
            .finish()
    }
}

impl OperatorCommandExpressionProfile {
    fn from_remote(info: remote::ExpressionProfile) -> Self {
        Self {
            id: info.id,
            account: info.account,
            cwds: info.cwds,
            interpreter: info.interpreter,
        }
    }

    fn to_remote(&self) -> remote::ExpressionProfile {
        remote::ExpressionProfile {
            id: self.id.clone(),
            account: self.account.clone(),
            cwds: self.cwds.clone(),
            interpreter: self.interpreter.clone(),
        }
    }
}

/// One human intent. An attempted intent remains consumed after transport loss.
pub struct OperatorCommandIntent {
    /// Makes the request ID, digest and checks for both routes.
    intent: Intent,
    scope: Arc<ReceiptSource>,
    /// What the sealed route sends. `None` for the direct route.
    #[cfg(all(unix, feature = "cloud-files"))]
    sealed: Option<sealed::Start>,
}

/// Never shows the command, its receipt or the node.
impl fmt::Debug for OperatorCommandIntent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OperatorCommandIntent")
            .field("sealed", &self.is_sealed())
            .finish_non_exhaustive()
    }
}

enum Intent {
    Fixed(remote::Intent),
    Expression(remote::ExpressionIntent),
}

impl OperatorCommandIntent {
    fn fixed(
        node: &NodeId,
        scope: &Arc<ReceiptSource>,
        profile: &str,
        cwd: &str,
        argv: Vec<String>,
    ) -> Result<Self, OperatorCommandError> {
        remote::Intent::new(node.clone(), profile.into(), cwd.into(), argv)
            .map(|intent| Self::direct(Intent::Fixed(intent), scope))
            .map_err(OperatorCommandError::from_remote)
    }

    fn expression(
        node: &NodeId,
        scope: &Arc<ReceiptSource>,
        profile: &OperatorCommandExpressionProfile,
        cwd: &str,
        expression: &str,
    ) -> Result<Self, OperatorCommandError> {
        remote::ExpressionIntent::new(
            node.clone(),
            &profile.to_remote(),
            cwd.into(),
            expression.into(),
        )
        .map(|intent| Self::direct(Intent::Expression(intent), scope))
        .map_err(OperatorCommandError::from_remote)
    }

    fn direct(intent: Intent, scope: &Arc<ReceiptSource>) -> Self {
        Self {
            intent,
            scope: Arc::clone(scope),
            #[cfg(all(unix, feature = "cloud-files"))]
            sealed: None,
        }
    }

    fn is_sealed(&self) -> bool {
        #[cfg(all(unix, feature = "cloud-files"))]
        {
            self.sealed.is_some()
        }
        #[cfg(not(all(unix, feature = "cloud-files")))]
        {
            false
        }
    }

    fn wire(&self) -> &remote::Receipt {
        match &self.intent {
            Intent::Fixed(intent) => intent.receipt(),
            Intent::Expression(intent) => intent.receipt(),
        }
    }

    /// The route, request ID and digest for metadata reconciliation on this source.
    #[must_use]
    pub fn receipt(&self) -> OperatorCommandReceipt {
        OperatorCommandReceipt::new(self.wire().clone(), Arc::clone(&self.scope))
            .with_route(self.is_sealed())
    }
}

/// Observed command lifecycle. The outcome of an uncertain submission may be
/// reconciled by presenting its receipt on the original pinned node.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum OperatorCommandState {
    /// The destination reserved the request and is preparing execution.
    Pending,
    /// The launcher released the command for execution.
    Running,
    /// The destination recorded a cancellation request and is awaiting cleanup.
    Cancelling,
    /// The launcher observed the process exit and confirmed cleanup.
    Exited,
    /// The launcher confirmed cleanup after cancellation.
    Cancelled,
    /// The destination ended execution after the command authority changed.
    Revoked,
    /// The command reached its execution time limit.
    TimedOut,
    /// The destination refused execution before release.
    Refused,
    /// The destination could not establish a definitive outcome.
    OutcomeUnknown,
}

impl OperatorCommandState {
    fn from_remote(state: remote::CommandState) -> Self {
        use remote::CommandState as R;
        match state {
            R::Pending => Self::Pending,
            R::Running => Self::Running,
            R::Cancelling => Self::Cancelling,
            R::Exited => Self::Exited,
            R::Cancelled => Self::Cancelled,
            R::Revoked => Self::Revoked,
            R::TimedOut => Self::TimedOut,
            R::Refused => Self::Refused,
            R::OutcomeUnknown => Self::OutcomeUnknown,
        }
    }
}

/// Command receipt and metadata. No command output is present in status replies.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct OperatorCommandStatus {
    /// Reference for looking up or cancelling this exact command.
    pub receipt: OperatorCommandReceipt,
    /// Execution profile selected by the original command.
    pub profile: String,
    /// Configured workspace selector for the destination working directory.
    pub cwd: String,
    /// Lifecycle state reported by the selected destination.
    pub state: OperatorCommandState,
    /// Exit code when the launcher observed a normal process exit.
    pub exit_code: Option<i32>,
    /// Signal number when the launcher observed a signal terminate the process.
    pub signal: Option<i32>,
    /// Number of stdout bytes retained for delivery to the original stream.
    pub stdout_bytes: u64,
    /// Number of stderr bytes retained for delivery to the original stream.
    pub stderr_bytes: u64,
    /// Whether stdout exceeded its capture limit.
    pub stdout_truncated: bool,
    /// Whether stderr exceeded its capture limit.
    pub stderr_truncated: bool,
    /// Whether this status came over the sealed route.
    pub sealed: bool,
}

impl OperatorCommandStatus {
    fn from_remote(
        status: remote::CommandStatus,
        scope: &Arc<ReceiptSource>,
        sealed: bool,
    ) -> Self {
        Self {
            receipt: OperatorCommandReceipt::new(status.receipt, Arc::clone(scope))
                .with_route(sealed),
            profile: status.profile,
            cwd: status.cwd,
            state: OperatorCommandState::from_remote(status.state),
            exit_code: status.exit_code,
            signal: status.signal,
            stdout_bytes: status.stdout_bytes,
            stderr_bytes: status.stderr_bytes,
            stdout_truncated: status.stdout_truncated,
            stderr_truncated: status.stderr_truncated,
            sealed,
        }
    }
}

/// An independent output channel. Offsets start at zero on each channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OperatorCommandChannel {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

/// Raw bytes for an application-owned display or explicit share action.
#[non_exhaustive]
pub struct OperatorCommandOutput {
    /// Stream that emitted these bytes.
    pub channel: OperatorCommandChannel,
    /// Byte offset of the block within its individual stream.
    pub offset: u64,
    /// Untrusted output bytes for application-controlled rendering.
    pub bytes: Vec<u8>,
}

impl fmt::Debug for OperatorCommandOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OperatorCommandOutput")
            .field("channel", &self.channel)
            .field("offset", &self.offset)
            .field("len", &self.bytes.len())
            .finish()
    }
}

/// Render at most 64 KiB of input bytes as plain text. Escapes control and
/// directional formatting characters so output can be printed as inert text.
/// Sharing or sending the returned text is an application decision.
#[must_use]
pub fn operator_command_text(bytes: &[u8]) -> String {
    let mut out = String::new();
    for character in String::from_utf8_lossy(&bytes[..bytes.len().min(64 * 1024)]).chars() {
        match character {
            '\n' | '\t' => out.push(character),
            ch if ch.is_control()
                || matches!(ch,
                '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' |
                '\u{2060}'..='\u{206f}' | '\u{feff}') =>
            {
                out.extend(ch.escape_unicode())
            }
            ch => out.push(ch),
        }
    }
    out
}

/// Stream events for one acknowledged command submission.
#[derive(Debug)]
#[non_exhaustive]
pub enum OperatorCommandEvent {
    /// A bounded block from one output channel.
    Output(OperatorCommandOutput),
    /// The final lifecycle and output metadata for this stream.
    Finished(OperatorCommandStatus),
}

/// A command operation or observation error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum OperatorCommandError {
    /// The arguments are invalid or the intent has already been attempted.
    Invalid,
    /// The intent or receipt belongs to a different authenticated source.
    ForeignSource,
    /// The client could not generate a random request ID.
    Random,
    /// The server refused the requested operation on authority grounds.
    Denied,
    /// The selected command service is currently unavailable.
    Unavailable,
    /// The request ID already belongs to a different command digest.
    Conflict,
    /// The server could not reserve capacity for the operation.
    Busy,
    /// The server returned no receipt for the supplied reference.
    NotFound,
    /// The connection ended before a non-mutating operation completed.
    Transport,
    /// The reply deadline expired on a non-mutating operation.
    Timeout,
    /// The peer returned an invalid or unexpected reply.
    Protocol,
    /// The authenticated server denied further stream access. The execution outcome is unknown.
    StreamDenied,
    /// A mutation or its final result could not be confirmed. Reconcile on the original source.
    OutcomeUnknown,
}

impl fmt::Display for OperatorCommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Invalid => "invalid or already attempted operator command operation",
            Self::ForeignSource => "operator command reference belongs to a different source",
            Self::Random => "operator command request ID unavailable",
            Self::Denied => "operator command grant refused",
            Self::Unavailable => "operator command service unavailable",
            Self::Conflict => "operator command receipt conflicts with the original request",
            Self::Busy => "operator command service at capacity",
            Self::NotFound => "operator command receipt was not found",
            Self::Transport => "operator command connection ended",
            Self::Timeout => "operator command reply exceeded its deadline",
            Self::Protocol => "invalid operator command reply",
            Self::StreamDenied => {
                "operator command stream access withdrawn; use the original receipt for the outcome"
            }
            Self::OutcomeUnknown => {
                "operator command outcome is unknown. Use the original receipt on the same target."
            }
        })
    }
}

impl std::error::Error for OperatorCommandError {}

impl OperatorCommandError {
    fn from_remote(error: remote::CommandError) -> Self {
        use remote::{CommandError as E, Refusal as R};
        match error {
            E::Invalid | E::Refused(R::Invalid) => Self::Invalid,
            E::Random => Self::Random,
            E::Refused(R::Denied) => Self::Denied,
            E::Refused(R::Unavailable) => Self::Unavailable,
            E::Refused(R::Conflict) => Self::Conflict,
            E::Refused(R::Busy) => Self::Busy,
            E::Refused(R::NotFound) => Self::NotFound,
            E::Transport => Self::Transport,
            E::Timeout => Self::Timeout,
            E::OutcomeUnknown => Self::OutcomeUnknown,
            E::StreamDenied => Self::StreamDenied,
            _ => Self::Protocol,
        }
    }
}

/// The one way that all operations of a connection take.
enum Route {
    Direct(Box<remote::Connection>),
    #[cfg(all(unix, feature = "cloud-files"))]
    Sealed(Box<sealed::Connection>),
}

/// An intent or receipt of one route never moves to the other one.
fn require_same_route(connection: bool, command: bool) -> Result<bool, OperatorCommandError> {
    (connection == command)
        .then_some(connection)
        .ok_or(OperatorCommandError::Invalid)
}

/// One dedicated command connection. Acknowledged stream output is scoped to it.
/// Over the sealed route the host also ends a command with its connection.
pub struct OperatorCommandConnection {
    route: Route,
    _rollover: Option<Arc<MountedRollover>>,
    profiles: Vec<OperatorCommandProfile>,
    expression_profiles: Vec<OperatorCommandExpressionProfile>,
    scope: Arc<ReceiptSource>,
}

impl OperatorCommandConnection {
    #[cfg(all(unix, feature = "fleet"))]
    pub(crate) async fn fleet_offer(
        &mut self,
        profile: &str,
        id: String,
    ) -> Result<
        (
            harw_protocol::fleet_process::ProcessOffer,
            OperatorCommandReceipt,
        ),
        OperatorCommandError,
    > {
        let offer = self
            .direct()?
            .prepare_fleet_process(profile, id)
            .await
            .map_err(OperatorCommandError::from_remote)?;
        let receipt =
            OperatorCommandReceipt::new(offer.placement.receipt.clone(), self.scope.clone());
        Ok((offer, receipt))
    }

    #[cfg(all(unix, feature = "fleet"))]
    pub(crate) async fn fleet_commit(
        &mut self,
        offer: &harw_protocol::fleet_process::ProcessOffer,
    ) -> Result<OperatorCommandStatus, OperatorCommandError> {
        let status = self
            .direct()?
            .commit_fleet_process(offer)
            .await
            .map_err(OperatorCommandError::from_remote)?;
        Ok(OperatorCommandStatus::from_remote(
            status,
            &self.scope,
            false,
        ))
    }

    /// Fleet processes exist only on the direct route.
    #[cfg(all(unix, feature = "fleet"))]
    fn direct(&mut self) -> Result<&mut remote::Connection, OperatorCommandError> {
        match &mut self.route {
            Route::Direct(connection) => Ok(connection.as_mut()),
            #[cfg(feature = "cloud-files")]
            Route::Sealed(_) => Err(OperatorCommandError::Invalid),
        }
    }

    fn node(&self) -> &NodeId {
        match &self.route {
            Route::Direct(connection) => connection.node(),
            #[cfg(all(unix, feature = "cloud-files"))]
            Route::Sealed(connection) => connection.node(),
        }
    }

    fn route_retired(&self) -> bool {
        match &self.route {
            Route::Direct(connection) => connection.route_retired(),
            // Its requests fail once the visit has ended.
            #[cfg(all(unix, feature = "cloud-files"))]
            Route::Sealed(_) => false,
        }
    }

    /// Whether this connection uses the sealed route. A [`OperatorCommandStatus`]
    /// says whether a command really used it.
    #[must_use]
    pub fn is_sealed(&self) -> bool {
        match &self.route {
            Route::Direct(_) => false,
            #[cfg(all(unix, feature = "cloud-files"))]
            Route::Sealed(_) => true,
        }
    }

    /// Like [`OperatorCommandClient::prepare`], but for the route of this
    /// connection. The receipt names the route, so save it before submitting.
    /// Only a connection with the same route accepts the intent.
    pub fn prepare(
        &self,
        profile: &str,
        cwd: &str,
        argv: Vec<String>,
    ) -> Result<OperatorCommandIntent, OperatorCommandError> {
        #[cfg(all(unix, feature = "cloud-files"))]
        if self.is_sealed() {
            let start = sealed::Start::fixed(profile, cwd, argv.clone());
            let mut intent =
                OperatorCommandIntent::fixed(self.node(), &self.scope, profile, cwd, argv)?;
            intent.sealed = Some(start);
            return Ok(intent);
        }
        OperatorCommandIntent::fixed(self.node(), &self.scope, profile, cwd, argv)
    }

    /// Like [`OperatorCommandClient::prepare_expression`], but for the route of
    /// this connection. The same rules for the human's confirmation apply.
    pub fn prepare_expression(
        &self,
        profile: &OperatorCommandExpressionProfile,
        cwd: &str,
        expression: &str,
    ) -> Result<OperatorCommandIntent, OperatorCommandError> {
        let intent =
            OperatorCommandIntent::expression(self.node(), &self.scope, profile, cwd, expression)?;
        #[cfg(all(unix, feature = "cloud-files"))]
        if self.is_sealed() {
            let start = sealed::Start::expression(profile, cwd, expression);
            return Ok(OperatorCommandIntent {
                sealed: Some(start),
                ..intent
            });
        }
        Ok(intent)
    }

    /// The authenticated node ID.
    #[must_use]
    pub fn node_id(&self) -> &str {
        self.node().as_str()
    }

    /// The fixed profiles that were granted and ready during negotiation.
    #[must_use]
    pub fn profiles(&self) -> &[OperatorCommandProfile] {
        if self.route_retired() {
            &[]
        } else {
            &self.profiles
        }
    }

    /// The shell expression profiles that were granted and ready during
    /// negotiation. Empty when the operator did not enable any.
    #[must_use]
    pub fn expression_profiles(&self) -> &[OperatorCommandExpressionProfile] {
        if self.route_retired() {
            &[]
        } else {
            &self.expression_profiles
        }
    }

    /// Whether this connection is receiving output for a newly submitted command.
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        match &self.route {
            Route::Direct(connection) => connection.is_streaming(),
            #[cfg(all(unix, feature = "cloud-files"))]
            Route::Sealed(connection) => connection.is_streaming(),
        }
    }

    /// Submit the intent once. OutcomeUnknown can be reconciled via status.
    pub async fn submit(
        &mut self,
        intent: &mut OperatorCommandIntent,
    ) -> Result<OperatorCommandStatus, OperatorCommandError> {
        self.require_scope(&intent.scope)?;
        let sealed = require_same_route(self.is_sealed(), intent.is_sealed())?;
        let status = match &mut self.route {
            Route::Direct(connection) => {
                let submitted = match &mut intent.intent {
                    Intent::Fixed(intent) => connection.submit(intent).await,
                    Intent::Expression(intent) => connection.submit_expression(intent).await,
                };
                submitted.map_err(OperatorCommandError::from_remote)?
            }
            #[cfg(all(unix, feature = "cloud-files"))]
            Route::Sealed(connection) => {
                let receipt = intent.wire().clone();
                let Some(start) = &mut intent.sealed else {
                    return Err(OperatorCommandError::Invalid);
                };
                connection
                    .submit(receipt, start, &self.profiles, &self.expression_profiles)
                    .await?
            }
        };
        Ok(OperatorCommandStatus::from_remote(
            status,
            &self.scope,
            sealed,
        ))
    }

    /// Look up the durable receipt on a fresh connection. An absent record leaves
    /// an uncertain submission unresolved.
    pub async fn status(
        &mut self,
        receipt: &OperatorCommandReceipt,
    ) -> Result<OperatorCommandStatus, OperatorCommandError> {
        receipt.require_source(&self.scope)?;
        let sealed = require_same_route(self.is_sealed(), receipt.is_sealed())?;
        let status = match &mut self.route {
            Route::Direct(connection) => connection
                .status(receipt.wire())
                .await
                .map_err(OperatorCommandError::from_remote)?,
            #[cfg(all(unix, feature = "cloud-files"))]
            Route::Sealed(connection) => connection.status(receipt.wire()).await?,
        };
        Ok(OperatorCommandStatus::from_remote(
            status,
            &self.scope,
            sealed,
        ))
    }

    /// Request cancellation on a fresh connection. Query status for the final outcome.
    pub async fn cancel(
        &mut self,
        receipt: &OperatorCommandReceipt,
    ) -> Result<OperatorCommandStatus, OperatorCommandError> {
        receipt.require_source(&self.scope)?;
        let sealed = require_same_route(self.is_sealed(), receipt.is_sealed())?;
        let status = match &mut self.route {
            Route::Direct(connection) => connection
                .cancel(receipt.wire())
                .await
                .map_err(OperatorCommandError::from_remote)?,
            #[cfg(all(unix, feature = "cloud-files"))]
            Route::Sealed(connection) => connection.cancel(receipt.wire()).await?,
        };
        Ok(OperatorCommandStatus::from_remote(
            status,
            &self.scope,
            sealed,
        ))
    }

    /// Read the next event. A pending read can be cancelled by the caller.
    pub async fn next_event(&mut self) -> Result<OperatorCommandEvent, OperatorCommandError> {
        let event = match &mut self.route {
            Route::Direct(connection) => connection
                .next_event()
                .await
                .map_err(OperatorCommandError::from_remote)?,
            #[cfg(all(unix, feature = "cloud-files"))]
            Route::Sealed(connection) => connection.next_event().await?,
        };
        match event {
            remote::Event::Output(block) => {
                Ok(OperatorCommandEvent::Output(OperatorCommandOutput {
                    channel: match block.channel {
                        remote::Channel::Stdout => OperatorCommandChannel::Stdout,
                        remote::Channel::Stderr => OperatorCommandChannel::Stderr,
                    },
                    offset: block.offset,
                    bytes: block.bytes,
                }))
            }
            remote::Event::Finished(status) => Ok(OperatorCommandEvent::Finished(
                OperatorCommandStatus::from_remote(status, &self.scope, self.is_sealed()),
            )),
            _ => Err(OperatorCommandError::OutcomeUnknown),
        }
    }

    fn require_scope(&self, scope: &Arc<ReceiptSource>) -> Result<(), OperatorCommandError> {
        Arc::ptr_eq(scope, &self.scope)
            .then_some(())
            .ok_or(OperatorCommandError::ForeignSource)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct OfflineSigner;

    impl crate::NodeSigner for OfflineSigner {
        fn sign<'a>(
            &'a self,
            _: &'a str,
            _: &'a [u8],
        ) -> crate::BoxFuture<'a, Result<Vec<u8>, crate::SigningError>> {
            Box::pin(async { panic!("receipt checking must never sign or dial") })
        }
    }

    pub(super) fn target(node: &str, key: &str, port: u16) -> ConnectionProfile {
        ConnectionProfile::from_json(&serde_json::json!({
            "version": 1,
            "label": "lab",
            "server_node_id": node,
            "server_public_key_hex": key.repeat(1952),
            "onion": format!("2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:{port}"),
        }).to_string()).expect("valid test profile")
    }

    pub(super) fn client(
        profile: &ConnectionProfile,
        node: &str,
        key: u8,
    ) -> OperatorCommandClient {
        let credentials = crate::NodeCredentials::new(node, vec![key; 1952], OfflineSigner)
            .expect("valid test credential");
        NodeContext::new(credentials, std::slice::from_ref(profile))
            .expect("pinned test context")
            .operator_commands(profile)
            .expect("command client for a pinned source")
    }

    #[tokio::test]
    async fn managed_command_entry_cannot_downgrade_to_the_ordinary_profile() {
        let ordinary = client(&target("server-a", "11", 443), "caller-a", 4);
        let result = ordinary
            .connect_managed_before(
                tokio::time::Instant::now() + std::time::Duration::from_secs(3),
                &ConnectCancellation::new(),
            )
            .await;
        assert!(matches!(
            result,
            Err(crate::SdkError::Rollover(crate::RolloverFailure::Scope))
        ));
    }

    #[test]
    fn restored_receipt_survives_locator_rotation_but_not_alias_repoint_or_credential_change() {
        let original = client(&target("server-a", "11", 443), "caller-a", 4);
        let intent = original
            .prepare("ops", "scratch", vec!["/usr/bin/true".into()])
            .expect("valid intent");
        let receipt =
            OperatorCommandReceipt::parse(&intent.receipt().token()).expect("valid saved receipt");
        let same_identity_on_new_locator = client(&target("server-a", "11", 444), "caller-a", 4);
        assert_eq!(
            same_identity_on_new_locator.validate_receipt(&receipt),
            Ok(())
        );
        for changed in [
            client(&target("server-b", "11", 443), "caller-a", 4),
            client(&target("server-a", "22", 443), "caller-a", 4),
            client(&target("server-a", "11", 443), "caller-b", 4),
            client(&target("server-a", "11", 443), "caller-a", 5),
        ] {
            assert_eq!(
                changed.validate_receipt(&receipt),
                Err(OperatorCommandError::ForeignSource)
            );
        }
    }

    #[test]
    fn expression_receipts_bind_the_text_folder_and_mode() {
        let client = client(&target("server-a", "11", 443), "caller-a", 4);
        let profile = OperatorCommandExpressionProfile {
            id: "ops".into(),
            account: "harw_shell".into(),
            cwds: vec!["scratch".into(), "reports".into()],
            interpreter: vec!["/usr/bin/bash".into(), "-c".into()],
        };
        let digest = |receipt: OperatorCommandReceipt| receipt.wire().digest;
        let prepare = |cwd: &str, expression: &str| {
            let intent = client
                .prepare_expression(&profile, cwd, expression)
                .expect("valid expression intent");
            assert!(!format!("{intent:?}").contains(expression));
            digest(intent.receipt())
        };
        let original = prepare("scratch", "uname -a | wc -c");
        assert_eq!(original, prepare("scratch", "uname -a | wc -c"));
        assert_ne!(original, prepare("scratch", "uname -a | wc -l"));
        assert_ne!(original, prepare("reports", "uname -a | wc -c"));
        let mut argv = profile.interpreter.clone();
        argv.push("uname -a | wc -c".into());
        let fixed = client
            .prepare("ops", "scratch", argv)
            .expect("valid fixed intent");
        assert_ne!(original, digest(fixed.receipt()));
        for (cwd, expression) in [("elsewhere", "id"), ("scratch", " "), ("scratch", "-x id")] {
            assert_eq!(
                client
                    .prepare_expression(&profile, cwd, expression)
                    .map(|intent| intent.receipt().token()),
                Err(OperatorCommandError::Invalid)
            );
        }
    }

    #[cfg(feature = "operator-command-shared-carrier")]
    #[test]
    fn shared_carrier_context_rejects_an_unpinned_descriptor_before_signing() {
        let trusted = target("server-a", "11", 443);
        let local = crate::NodeCredentials::new("caller-a", vec![4; 1952], OfflineSigner)
            .expect("valid test credential")
            .0;
        let context = NodeContext::from_transport_node(local, std::slice::from_ref(&trusted))
            .expect("trusted source");
        assert!(context.operator_commands(&trusted).is_ok());
        for (foreign, kind) in [
            (
                target("server-a", "22", 443),
                crate::RemoteConnectErrorKind::PinMismatch,
            ),
            (
                target("server-b", "11", 443),
                crate::RemoteConnectErrorKind::UnknownPeer,
            ),
        ] {
            assert!(matches!(
                context.operator_commands(&foreign),
                Err(crate::SdkError::RemoteConnect(error))
                    if error.kind() == kind
            ));
        }
    }

    #[test]
    fn display_escapes_terminal_and_bidi_commands() {
        let raw = b"safe\x1b]52;c;payload\x07\r\n\xe2\x80\xaeend";
        let text = operator_command_text(raw);
        assert_eq!(text, "safe\\u{1b}]52;c;payload\\u{7}\\u{d}\n\\u{202e}end");
        assert!(!text.contains('\x1b'));
        assert_eq!(
            operator_command_text(&vec![b'a'; 128 * 1024]).len(),
            64 * 1024
        );
    }
}
