//! Independent human commands over the current mobile Onion owner: fixed profiles
//! and separately granted shell expression profiles.

use std::{
    future::Future,
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

#[cfg(all(unix, feature = "local-host", feature = "android-vpn"))]
use harw_node_transport::LocalNode;
use harw_protocol::operator_command::valid_expression;
use harw_session_remote::{ConnectFailure, ConnectFailureKind};
use harwness_sdk::{
    ConnectionProfile, NodeContext, OperatorCommandChannel, OperatorCommandClient,
    OperatorCommandConnection, OperatorCommandError, OperatorCommandEvent,
    OperatorCommandExpressionProfile, OperatorCommandProfile, OperatorCommandReceipt,
    OperatorCommandState, OperatorCommandStatus, RemoteConnectErrorKind, SdkError,
};
use tokio::{runtime::Handle, sync::Mutex};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use super::{
    ConnectionRoute, Dialer, MobileCore, ValidatedProfile, cloud_files::MobileTransfers,
    route::OptionalOnionRoute,
};
use crate::ServerProfile;

mod capture;
mod receipts;
#[cfg(all(unix, feature = "local-host"))]
mod sealed;
use capture::OutputCapture;
use receipts::{ReceiptStore, StoredReceipt};

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error, uniffi::Error)]
pub enum MobileCommandError {
    #[error("Select a pinned Onion source while the phone's Onion connection is active")]
    OnionRequired,
    #[error("The pinned command source or enrolled identity changed")]
    ForeignSource,
    #[error("The command source is no longer active")]
    SourceChanged,
    #[error("The command service is unavailable")]
    Unavailable,
    #[error("The source did not grant this command operation")]
    Denied,
    #[error("The source withdrew command access")]
    Revoked,
    #[error("The source withdrew command stream access. Use the saved receipt for the outcome")]
    StreamDenied,
    #[error("The command service is busy")]
    Busy,
    #[error("This catalog entry or operation is no longer valid")]
    Invalid,
    #[error("The reviewed profile changed. Load and review a current profile")]
    ProfileChanged,
    #[error("The command receipt could not be saved or read")]
    Storage,
    #[error("The original outcome is still unresolved")]
    Unresolved,
    #[error("The outcome is unknown. Use the saved receipt at the original pinned source")]
    OutcomeUnknown,
    #[error("The command service returned an invalid response")]
    Protocol,
}

type Result<T> = std::result::Result<T, MobileCommandError>;

impl From<OperatorCommandError> for MobileCommandError {
    fn from(error: OperatorCommandError) -> Self {
        use OperatorCommandError as E;
        match error {
            E::ForeignSource => Self::ForeignSource,
            E::Denied => Self::Denied,
            E::Busy => Self::Busy,
            E::NotFound => Self::Unresolved,
            E::OutcomeUnknown => Self::OutcomeUnknown,
            E::StreamDenied => Self::StreamDenied,
            E::Invalid | E::Random | E::Conflict => Self::Invalid,
            E::Unavailable | E::Timeout | E::Transport => Self::Unavailable,
            _ => Self::Protocol,
        }
    }
}

impl From<ConnectFailure> for MobileCommandError {
    fn from(error: ConnectFailure) -> Self {
        match error.kind() {
            ConnectFailureKind::PinMismatch | ConnectFailureKind::UnknownPeer => {
                Self::ForeignSource
            }
            ConnectFailureKind::Cancelled => Self::SourceChanged,
            ConnectFailureKind::AuthorityDenied => Self::Denied,
            ConnectFailureKind::AuthorityRevoked => Self::Revoked,
            ConnectFailureKind::Protocol => Self::Protocol,
            _ => Self::Unavailable,
        }
    }
}

impl From<SdkError> for MobileCommandError {
    fn from(error: SdkError) -> Self {
        #[cfg(all(unix, feature = "android-vpn"))]
        let error = match error {
            SdkError::Rollover(harwness_sdk::RolloverFailure::Connect(error)) => {
                SdkError::RemoteConnect(error)
            }
            SdkError::Rollover(
                harwness_sdk::RolloverFailure::Scope | harwness_sdk::RolloverFailure::Signature,
            ) => return Self::ForeignSource,
            SdkError::Rollover(harwness_sdk::RolloverFailure::Stale) => return Self::SourceChanged,
            other => other,
        };
        if let SdkError::RemoteConnect(error) = error {
            return match error.kind() {
                RemoteConnectErrorKind::PinMismatch | RemoteConnectErrorKind::UnknownPeer => {
                    Self::ForeignSource
                }
                RemoteConnectErrorKind::AuthorityDenied => Self::Denied,
                RemoteConnectErrorKind::AuthorityRevoked => Self::Revoked,
                RemoteConnectErrorKind::Cancelled => Self::SourceChanged,
                RemoteConnectErrorKind::Protocol => Self::Protocol,
                _ => Self::Unavailable,
            };
        }
        Self::Unavailable
    }
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileCommandProfile {
    pub id: String,
    pub account: String,
    pub cwd: String,
    pub argv: Vec<String>,
}

impl From<&OperatorCommandProfile> for MobileCommandProfile {
    fn from(profile: &OperatorCommandProfile) -> Self {
        Self {
            id: profile.id.clone(),
            account: profile.account.clone(),
            cwd: profile.cwd.clone(),
            argv: profile.argv.clone(),
        }
    }
}

/// A profile for shell expressions that the operator of this source enabled.
/// `cwds` are the working directories the user may choose from.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileCommandExpressionProfile {
    pub id: String,
    pub account: String,
    pub cwds: Vec<String>,
    pub interpreter: Vec<String>,
}

impl From<&OperatorCommandExpressionProfile> for MobileCommandExpressionProfile {
    fn from(profile: &OperatorCommandExpressionProfile) -> Self {
        Self {
            id: profile.id.clone(),
            account: profile.account.clone(),
            cwds: profile.cwds.clone(),
            interpreter: profile.interpreter.clone(),
        }
    }
}

fn require_reviewed_profile(
    reviewed: &MobileCommandProfile,
    negotiated: impl IntoIterator<Item = MobileCommandProfile>,
) -> Result<()> {
    negotiated
        .into_iter()
        .any(|profile| &profile == reviewed)
        .then_some(())
        .ok_or(MobileCommandError::ProfileChanged)
}

#[derive(Clone, uniffi::Record)]
pub struct MobileCommandReceipt {
    pub id: String,
    pub profile: String,
    pub cwd: String,
}

#[derive(Clone, Copy, uniffi::Enum)]
pub enum MobileCommandState {
    Pending,
    Running,
    Cancelling,
    Exited,
    Cancelled,
    Revoked,
    TimedOut,
    Refused,
    OutcomeUnknown,
}

impl From<OperatorCommandState> for MobileCommandState {
    fn from(state: OperatorCommandState) -> Self {
        use OperatorCommandState as S;
        match state {
            S::Pending => Self::Pending,
            S::Running => Self::Running,
            S::Cancelling => Self::Cancelling,
            S::Exited => Self::Exited,
            S::Cancelled => Self::Cancelled,
            S::Revoked => Self::Revoked,
            S::TimedOut => Self::TimedOut,
            S::Refused => Self::Refused,
            _ => Self::OutcomeUnknown,
        }
    }
}

#[derive(uniffi::Record)]
pub struct MobileCommandStatus {
    pub receipt: MobileCommandReceipt,
    pub state: MobileCommandState,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    /// Whether this answer came over the sealed route.
    #[uniffi(default = false)]
    pub sealed: bool,
}

/// The private view of one selection. Its retirement cancels only C1 operations.
#[derive(uniffi::Object)]
pub struct MobileCommandSource {
    runtime: Handle,
    dialer: Dialer,
    target: ValidatedProfile,
    route: OptionalOnionRoute,
    #[cfg(all(unix, feature = "android-vpn"))]
    managed: bool,
    client: OperatorCommandClient,
    receipts: ReceiptStore,
    link_stop: CancellationToken,
    visit_stop: CancellationToken,
    /// Without it new commands take the direct route.
    #[cfg(all(unix, feature = "local-host"))]
    files: Option<sealed::CommandFiles>,
    #[cfg(all(unix, feature = "local-host", feature = "android-vpn"))]
    local: LocalNode,
}

#[uniffi::export]
impl MobileCore {
    /// Select a separately pinned publisher under the current cloud Onion link.
    /// Kotlin supplies the explicitly selected pin and the app's no-backup directory.
    pub fn operator_command_source(
        &self,
        anchor: ServerProfile,
        target: ServerProfile,
        private_directory: String,
    ) -> Result<Arc<MobileCommandSource>> {
        self.command_source(anchor, target, private_directory, None)
    }

    /// Like [`Self::operator_command_source`], but commands take the sealed route wherever
    /// the source offers it. The keys come from `transfers`, which this does not keep open.
    /// A build without sealed commands uses the direct route.
    pub fn operator_command_source_with_files(
        &self,
        anchor: ServerProfile,
        target: ServerProfile,
        private_directory: String,
        transfers: Arc<MobileTransfers>,
    ) -> Result<Arc<MobileCommandSource>> {
        self.command_source(anchor, target, private_directory, Some(transfers))
    }
}

impl MobileCore {
    fn command_source(
        &self,
        anchor: ServerProfile,
        target: ServerProfile,
        private_directory: String,
        transfers: Option<Arc<MobileTransfers>>,
    ) -> Result<Arc<MobileCommandSource>> {
        #[cfg(all(unix, feature = "local-host"))]
        let files =
            transfers.map(|transfers| sealed::CommandFiles::new(&transfers, &anchor, &target));
        #[cfg(not(all(unix, feature = "local-host")))]
        drop(transfers);
        let anchor =
            ValidatedProfile::new(anchor).map_err(|_| MobileCommandError::ForeignSource)?;
        let target =
            ValidatedProfile::new(target).map_err(|_| MobileCommandError::ForeignSource)?;
        if anchor.onion.is_none() || target.onion.is_none() {
            return Err(MobileCommandError::OnionRequired);
        }
        if target.expected_node == *self.local.node_id() {
            return Err(MobileCommandError::ForeignSource);
        }
        let link_stop = {
            let state = self.shared.state();
            if state.route != Some(ConnectionRoute::Onion)
                || state.phase != crate::ConnectionPhase::Connected
            {
                return Err(MobileCommandError::OnionRequired);
            }
            let link = state
                .active()
                .map_err(|_| MobileCommandError::SourceChanged)?;
            if !state
                .profile
                .as_ref()
                .is_some_and(|p| p.same_route_authority(&anchor))
            {
                return Err(MobileCommandError::SourceChanged);
            }
            link.stop.clone()
        };
        let route = self.shared.dialer.auxiliary_onion_route(&anchor)?;
        let profile = ConnectionProfile::from_json(
            &serde_json::json!({
                "version": target.profile.version,
                "label": target.profile.label,
                "server_node_id": target.profile.server_node_id,
                "server_public_key_hex": target.profile.server_public_key_hex,
                "onion": target.profile.onion,
            })
            .to_string(),
        )
        .map_err(|_| MobileCommandError::ForeignSource)?;
        let client =
            NodeContext::from_transport_node(self.local.clone(), std::slice::from_ref(&profile))?
                .operator_commands(&profile)?;
        #[cfg(all(unix, feature = "android-vpn"))]
        let (client, managed) = match self.shared.dialer.managed_for(&target, &self.local) {
            Some(mounted) => {
                self.shared.dialer.bind_managed(&anchor, &mounted)?;
                (client.with_managed_rollover(mounted.owner.clone())?, true)
            }
            None => (client, false),
        };
        let source = Arc::new(MobileCommandSource {
            runtime: self
                .runtime
                .as_ref()
                .ok_or(MobileCommandError::Unavailable)?
                .handle()
                .clone(),
            dialer: self.shared.dialer.clone(),
            target,
            route,
            #[cfg(all(unix, feature = "android-vpn"))]
            managed,
            client,
            receipts: ReceiptStore::new(PathBuf::from(private_directory))?,
            link_stop,
            visit_stop: CancellationToken::new(),
            #[cfg(all(unix, feature = "local-host"))]
            files,
            #[cfg(all(unix, feature = "local-host", feature = "android-vpn"))]
            local: self.local.clone(),
        });
        source.require_live()?;
        Ok(source)
    }
}

impl MobileCommandSource {
    fn require_live(&self) -> Result<()> {
        if self.visit_stop.is_cancelled()
            || self.link_stop.is_cancelled()
            || self.route.lifetime.is_retired()
        {
            return Err(MobileCommandError::SourceChanged);
        }
        Ok(())
    }

    async fn live<T>(
        &self,
        retired: MobileCommandError,
        operation: impl Future<Output = T>,
    ) -> Result<T> {
        tokio::select! {
            biased;
            () = self.visit_stop.cancelled() => Err(retired),
            () = self.link_stop.cancelled() => Err(retired),
            () = self.route.lifetime.retired() => Err(retired),
            result = operation => Ok(result),
        }
    }

    /// For a new command, or for the status or cancellation of a saved receipt.
    async fn connected(
        &self,
        receipt: Option<&OperatorCommandReceipt>,
    ) -> Result<OperatorCommandConnection> {
        self.require_live()?;
        let connection = self
            .live(
                MobileCommandError::SourceChanged,
                Box::pin(self.dial(receipt)),
            )
            .await??;
        self.require_live()?;
        if connection.node_id() != self.client.node_id() {
            return Err(MobileCommandError::ForeignSource);
        }
        Ok(connection)
    }

    /// A receipt decides its route alone. Without one the source is asked for the sealed
    /// route first, and only its clear no leads to the direct one.
    async fn dial(
        &self,
        receipt: Option<&OperatorCommandReceipt>,
    ) -> Result<OperatorCommandConnection> {
        #[cfg(all(unix, feature = "local-host"))]
        if receipt.is_none_or(OperatorCommandReceipt::is_sealed)
            && let Some(files) = &self.files
        {
            #[cfg(feature = "android-vpn")]
            let mounted = self.dialer.managed_for(&self.target, &self.local);
            if let Some(connection) = files.connect(&self.client, receipt).await? {
                return Ok(connection);
            }
            // A Files visit also ends as withdrawn when the phone's own managed route changes
            // under it. That is no answer of the source.
            #[cfg(feature = "android-vpn")]
            if self
                .dialer
                .managed_for(&self.target, &self.local)
                .as_ref()
                .map(Arc::as_ptr)
                != mounted.as_ref().map(Arc::as_ptr)
            {
                return Err(MobileCommandError::SourceChanged);
            }
        }
        if receipt.is_some_and(OperatorCommandReceipt::is_sealed) {
            return Err(MobileCommandError::Unavailable);
        }
        self.dial_direct().await
    }

    async fn dial_direct(&self) -> Result<OperatorCommandConnection> {
        #[cfg(all(unix, feature = "android-vpn"))]
        if self.managed {
            let deadline = tokio::time::Instant::now() + super::route::ONION_DIAL_TIMEOUT;
            return Box::pin(
                self.client
                    .connect_managed_before(deadline, &self.visit_stop),
            )
            .await
            .map_err(MobileCommandError::from);
        }
        let stream = self
            .dialer
            .dial_operator_command(&self.route, &self.target)
            .await?;
        self.client
            .connect_over(
                stream,
                &super::route::onion_transport_options(),
                &self.visit_stop,
            )
            .await
            .map_err(MobileCommandError::from)
    }

    async fn receipt_operation(
        self: &Arc<Self>,
        id: String,
        cancel: bool,
    ) -> Result<MobileCommandStatus> {
        let source = self.clone();
        on_runtime(&self.runtime, async move {
            source.require_live()?;
            // Source mismatches and invalid receipt documents fail before network activity.
            let entry = source.receipts.load(&source.client, &id)?;
            let receipt = entry.receipt()?;
            let mut connection = source.connected(Some(&receipt)).await?;
            let operation = async {
                if cancel {
                    connection.cancel(&receipt).await
                } else {
                    connection.status(&receipt).await
                }
            };
            let retired = if cancel {
                MobileCommandError::OutcomeUnknown
            } else {
                MobileCommandError::SourceChanged
            };
            let status = source.live(retired, operation).await??;
            source.require_live().map_err(|_| retired)?;
            entry.status(status)
        })
        .await
    }
}

#[uniffi::export]
impl MobileCommandSource {
    pub fn retire(&self) {
        self.visit_stop.cancel();
    }

    pub fn is_current(&self) -> bool {
        self.require_live().is_ok()
    }

    pub async fn await_retired(self: Arc<Self>) {
        let _ = self
            .live(
                MobileCommandError::SourceChanged,
                std::future::pending::<()>(),
            )
            .await;
    }

    pub async fn catalog(self: Arc<Self>) -> Result<Arc<MobileCommandCatalog>> {
        let source = self.clone();
        on_runtime(&self.runtime, async move {
            let connection = source.connected(None).await?;
            Ok(Arc::new(MobileCommandCatalog {
                source,
                profiles: connection
                    .profiles()
                    .iter()
                    .map(MobileCommandProfile::from)
                    .collect(),
                expressions: connection.expression_profiles().to_vec(),
                consumed: AtomicBool::new(false),
            }))
        })
        .await
    }

    pub async fn saved_receipts(self: Arc<Self>) -> Result<Vec<MobileCommandReceipt>> {
        let source = self.clone();
        on_runtime(&self.runtime, async move {
            source.require_live()?;
            let entries = source.receipts.entries(&source.client)?;
            source.require_live()?;
            Ok(entries)
        })
        .await
    }

    pub async fn status(self: Arc<Self>, receipt_id: String) -> Result<MobileCommandStatus> {
        self.receipt_operation(receipt_id, false).await
    }

    pub async fn cancel(self: Arc<Self>, receipt_id: String) -> Result<MobileCommandStatus> {
        self.receipt_operation(receipt_id, true).await
    }
}

async fn on_runtime<T: Send + 'static>(
    runtime: &Handle,
    operation: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    AbortOnDropHandle::new(runtime.spawn(operation))
        .await
        .map_err(|_| MobileCommandError::Unavailable)?
}

/// A review snapshot. Its negotiation socket closes before the snapshot is displayed.
#[derive(uniffi::Object)]
pub struct MobileCommandCatalog {
    source: Arc<MobileCommandSource>,
    profiles: Vec<MobileCommandProfile>,
    expressions: Vec<OperatorCommandExpressionProfile>,
    consumed: AtomicBool,
}

impl MobileCommandCatalog {
    /// Spend this catalog on one reviewed run.
    fn consume(&self, reviewed: Reviewed) -> Result<Arc<MobileCommandRun>> {
        if self.consumed.swap(true, Ordering::AcqRel) {
            return Err(MobileCommandError::Invalid);
        }
        Ok(Arc::new(MobileCommandRun {
            source: self.source.clone(),
            reviewed,
            entry: OnceLock::new(),
            state: Mutex::new(RunState::Prepared),
        }))
    }
}

/// The folder must be offered by the profile and the text must fit unchanged.
fn accepts_selection(cwds: &[String], cwd: &str, expression: &str) -> bool {
    cwds.iter().any(|offered| offered == cwd) && valid_expression(expression)
}

#[uniffi::export]
impl MobileCommandCatalog {
    pub fn profiles(&self) -> Vec<MobileCommandProfile> {
        self.profiles.clone()
    }

    /// Select a displayed profile ID. The account, cwd and full argv stay in this catalog.
    pub fn prepare(&self, profile_id: String) -> Result<Arc<MobileCommandRun>> {
        self.source.require_live()?;
        let profile = self
            .profiles
            .iter()
            .find(|p| p.id == profile_id)
            .ok_or(MobileCommandError::Invalid)?;
        self.consume(Reviewed::Fixed(profile.clone()))
    }

    /// Profiles that run a shell expression. Empty unless the operator enabled them.
    pub fn expression_profiles(&self) -> Vec<MobileCommandExpressionProfile> {
        self.expressions
            .iter()
            .map(MobileCommandExpressionProfile::from)
            .collect()
    }

    /// Whether this exact text can be reviewed and run as a shell expression.
    pub fn accepts_expression(&self, expression: String) -> bool {
        valid_expression(&expression)
    }

    /// Bind the exact text and folder the user confirmed to a displayed profile.
    /// A refused text or folder leaves this catalog usable.
    pub fn prepare_expression(
        &self,
        profile_id: String,
        cwd: String,
        expression: String,
    ) -> Result<Arc<MobileCommandRun>> {
        self.source.require_live()?;
        let profile = self
            .expressions
            .iter()
            .find(|profile| profile.id == profile_id)
            .filter(|profile| accepts_selection(&profile.cwds, &cwd, &expression))
            .ok_or(MobileCommandError::Invalid)?;
        self.consume(Reviewed::Expression {
            profile: profile.clone(),
            cwd,
            expression,
        })
    }
}

/// What the user confirmed. It has no Debug, so the text stays out of logs.
enum Reviewed {
    Fixed(MobileCommandProfile),
    Expression {
        profile: OperatorCommandExpressionProfile,
        cwd: String,
        expression: String,
    },
}

#[derive(uniffi::Object)]
pub struct MobileCommandRun {
    source: Arc<MobileCommandSource>,
    reviewed: Reviewed,
    entry: OnceLock<StoredReceipt>,
    state: Mutex<RunState>,
}

enum RunState {
    Prepared,
    Streaming {
        connection: OperatorCommandConnection,
        stdout: OutputCapture,
        stderr: OutputCapture,
    },
    Finished,
}

/// Sanitized display data. An object keeps output out of derived Kotlin or Rust Debug text.
#[derive(uniffi::Object)]
pub struct MobileCommandOutput {
    stdout: String,
    stderr: String,
    stdout_truncated: bool,
    stderr_truncated: bool,
}

#[uniffi::export]
impl MobileCommandOutput {
    pub fn stdout(&self) -> String {
        self.stdout.clone()
    }
    pub fn stderr(&self) -> String {
        self.stderr.clone()
    }
    pub fn stdout_truncated(&self) -> bool {
        self.stdout_truncated
    }
    pub fn stderr_truncated(&self) -> bool {
        self.stderr_truncated
    }
}

#[derive(uniffi::Record)]
pub struct MobileCommandUpdate {
    pub output: Option<Arc<MobileCommandOutput>>,
    pub finished: Option<MobileCommandStatus>,
}

#[uniffi::export]
impl MobileCommandRun {
    pub fn receipt(&self) -> Option<MobileCommandReceipt> {
        self.entry.get().map(StoredReceipt::summary)
    }

    pub fn is_streaming(&self) -> bool {
        self.state
            .try_lock()
            .is_ok_and(|state| matches!(*state, RunState::Streaming { .. }))
    }

    /// The receipt is privately and durably persisted before the first wire byte of submit.
    pub async fn submit(self: Arc<Self>) -> Result<MobileCommandStatus> {
        let run = self.clone();
        on_runtime(&self.source.runtime, async move {
            run.source.require_live()?;
            let mut state = run.state.try_lock().map_err(|_| MobileCommandError::Busy)?;
            if !matches!(*state, RunState::Prepared) {
                return Err(MobileCommandError::Invalid);
            }
            *state = RunState::Finished;
            let mut connection = run.source.connected(None).await?;
            // The connection fixes the route, which the stored receipt names with the profile
            // and folder, never the text.
            let (mut intent, id, cwd) = match &run.reviewed {
                Reviewed::Fixed(profile) => {
                    require_reviewed_profile(
                        profile,
                        connection.profiles().iter().map(MobileCommandProfile::from),
                    )?;
                    run.source.require_live()?;
                    let intent =
                        connection.prepare(&profile.id, &profile.cwd, profile.argv.clone())?;
                    (intent, &profile.id, &profile.cwd)
                }
                Reviewed::Expression {
                    profile,
                    cwd,
                    expression,
                } => {
                    if !connection.expression_profiles().contains(profile) {
                        return Err(MobileCommandError::ProfileChanged);
                    }
                    run.source.require_live()?;
                    let intent = connection.prepare_expression(profile, cwd, expression)?;
                    (intent, &profile.id, cwd)
                }
            };
            let receipt = StoredReceipt::new(&intent.receipt(), id, cwd);
            let entry = run.source.receipts.save_before(&receipt, || {
                run.entry
                    .set(receipt.clone())
                    .map_err(|_| MobileCommandError::Invalid)?;
                run.source.require_live()?;
                run.entry.get().ok_or(MobileCommandError::Invalid)
            })?;
            let status = run
                .source
                .live(
                    MobileCommandError::OutcomeUnknown,
                    connection.submit(&mut intent),
                )
                .await??;
            let status = entry.status(status)?;
            run.source
                .require_live()
                .map_err(|_| MobileCommandError::OutcomeUnknown)?;
            if connection.is_streaming() {
                *state = RunState::Streaming {
                    connection,
                    stdout: OutputCapture::default(),
                    stderr: OutputCapture::default(),
                };
            }
            Ok(status)
        })
        .await
    }

    /// Read bounded output or a final status. Retirement drops this exact stream.
    pub async fn next_update(self: Arc<Self>) -> Result<MobileCommandUpdate> {
        let run = self.clone();
        on_runtime(&self.source.runtime, async move {
            run.source.require_live()?;
            let mut state = run.state.try_lock().map_err(|_| MobileCommandError::Busy)?;
            if !matches!(*state, RunState::Streaming { .. }) {
                return Err(MobileCommandError::Invalid);
            }
            let RunState::Streaming {
                mut connection,
                mut stdout,
                mut stderr,
            } = std::mem::replace(&mut *state, RunState::Finished)
            else {
                unreachable!("streaming state checked under lock");
            };
            let update = run
                .source
                .live(MobileCommandError::OutcomeUnknown, connection.next_event())
                .await?
                .map_err(|error| match error {
                    OperatorCommandError::StreamDenied => MobileCommandError::StreamDenied,
                    _ => MobileCommandError::OutcomeUnknown,
                })?;
            let finished = match update {
                OperatorCommandEvent::Output(block) => {
                    let capture = match block.channel {
                        OperatorCommandChannel::Stdout => &mut stdout,
                        OperatorCommandChannel::Stderr => &mut stderr,
                    };
                    if !capture.push(block.offset, &block.bytes) {
                        return Err(MobileCommandError::OutcomeUnknown);
                    }
                    None
                }
                OperatorCommandEvent::Finished(status) => {
                    let state = status.state;
                    let status = run
                        .entry
                        .get()
                        .ok_or(MobileCommandError::OutcomeUnknown)?
                        .status(status)?;
                    if !matches!(
                        state,
                        OperatorCommandState::Exited
                            | OperatorCommandState::Cancelled
                            | OperatorCommandState::TimedOut
                            | OperatorCommandState::Refused
                    ) {
                        run.source
                            .require_live()
                            .map_err(|_| MobileCommandError::OutcomeUnknown)?;
                        return Ok(MobileCommandUpdate {
                            output: None,
                            finished: Some(status),
                        });
                    }
                    stdout.finish();
                    stderr.finish();
                    Some(status)
                }
                _ => return Err(MobileCommandError::OutcomeUnknown),
            };
            run.source
                .require_live()
                .map_err(|_| MobileCommandError::OutcomeUnknown)?;
            let output = Arc::new(MobileCommandOutput {
                stdout: stdout.text().to_owned(),
                stderr: stderr.text().to_owned(),
                stdout_truncated: stdout.truncated()
                    || finished
                        .as_ref()
                        .is_some_and(|status| status.stdout_truncated),
                stderr_truncated: stderr.truncated()
                    || finished
                        .as_ref()
                        .is_some_and(|status| status.stderr_truncated),
            });
            if finished.is_none() {
                *state = RunState::Streaming {
                    connection,
                    stdout,
                    stderr,
                };
            }
            Ok(MobileCommandUpdate {
                output: Some(output),
                finished,
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod expression_tests {
    use super::*;

    #[test]
    fn an_expression_needs_an_offered_folder_and_unchanged_plain_text() {
        let cwds = ["scratch".to_owned(), "reports".to_owned()];
        assert!(accepts_selection(&cwds, "reports", "uname -a |\n\twc -c "));
        assert!(!accepts_selection(&cwds, "/root", "id"));
        assert!(!accepts_selection(&[], "scratch", "id"));
        for refused in ["", " \n", "-x id", "+x id", "a\rb", "a\u{1b}b"] {
            assert!(!accepts_selection(&cwds, "scratch", refused), "{refused:?}");
        }
        assert!(!accepts_selection(&cwds, "scratch", &"\u{e4}".repeat(2049)));
    }
}
