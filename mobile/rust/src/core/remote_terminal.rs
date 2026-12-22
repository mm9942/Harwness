//! Mobile client for the authenticated human terminal capability.

use std::{future::Future, path::PathBuf, sync::Arc};

use harw_node_transport::node_key_fingerprint;
use harw_session_remote::{ConnectFailure, ConnectFailureKind};
use harwness_sdk::{
    ConnectionProfile, NodeContext, RemoteConnectErrorKind, SdkError, TerminalClient,
    TerminalConnection, TerminalDisconnect, TerminalError, TerminalEvent, TerminalOpenIntent,
    TerminalRefusal, TerminalSize, TerminalSnapshot, TerminalState,
};
use serde::{Deserialize, Serialize};
use tokio::{
    runtime::Handle,
    sync::{Mutex, OwnedSemaphorePermit, Semaphore},
};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use super::{ConnectionRoute, Dialer, MobileCore, ValidatedProfile, route::OptionalOnionRoute};
use crate::ServerProfile;

mod receipts;
mod screen;
mod text;
mod window;
mod writer;
use receipts::{Receipts, Scope};
pub use screen::MobileTerminalStyle;
pub use window::{
    MobileTerminalFrame, MobileTerminalPartialInput, MobileTerminalResizeReceipt,
    MobileTerminalRow, MobileTerminalRowChange, MobileTerminalScreenUpdate,
    MobileTerminalStreamIssue, MobileTerminalWindow,
};

// Keep these aligned with the Android terminal viewport limits.
const MAX_ROWS: u16 = 128;
const MAX_COLS: u16 = 240;

type Result<T> = std::result::Result<T, MobileTerminalError>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error, uniffi::Error)]
pub enum MobileTerminalError {
    #[error("A current pinned Onion connection is required")]
    OnionRequired,
    #[error("The original terminal source is no longer current")]
    SourceChanged,
    #[error("The server or enrolled phone identity could not be verified")]
    IdentityChanged,
    #[error("The selected source did not grant terminal access")]
    GrantRequired,
    #[error("The terminal service is unavailable")]
    Unavailable,
    #[error("The terminal profile changed. Refresh and review it")]
    ProfileChanged,
    #[error("The terminal operation is invalid")]
    Invalid,
    #[error("The terminal generation is no longer current")]
    Stale,
    #[error("The terminal service is busy")]
    Busy,
    #[error("The terminal receipt could not be saved or read")]
    Storage,
    #[error("Terminal outcome is unknown. Refresh the original source and check the receipt")]
    Unknown,
    #[error("The start folder is missing or not allowed. Nothing was started")]
    DirectoryUnavailable,
    #[error("The terminal service on the host needs an update. Nothing was started")]
    UpdateRequired,
}

impl From<ConnectFailure> for MobileTerminalError {
    fn from(error: ConnectFailure) -> Self {
        match error.kind() {
            ConnectFailureKind::PinMismatch | ConnectFailureKind::UnknownPeer => {
                Self::IdentityChanged
            }
            ConnectFailureKind::AuthorityDenied | ConnectFailureKind::AuthorityRevoked => {
                Self::GrantRequired
            }
            ConnectFailureKind::Cancelled => Self::SourceChanged,
            _ => Self::Unavailable,
        }
    }
}

impl From<SdkError> for MobileTerminalError {
    fn from(error: SdkError) -> Self {
        #[cfg(all(unix, feature = "android-vpn"))]
        let error = match error {
            SdkError::Rollover(harwness_sdk::RolloverFailure::Connect(error)) => {
                SdkError::RemoteConnect(error)
            }
            SdkError::Rollover(
                harwness_sdk::RolloverFailure::Scope | harwness_sdk::RolloverFailure::Signature,
            ) => return Self::IdentityChanged,
            SdkError::Rollover(harwness_sdk::RolloverFailure::Stale) => return Self::SourceChanged,
            other => other,
        };
        if let SdkError::RemoteConnect(error) = error {
            return match error.kind() {
                RemoteConnectErrorKind::PinMismatch | RemoteConnectErrorKind::UnknownPeer => {
                    Self::IdentityChanged
                }
                RemoteConnectErrorKind::AuthorityDenied
                | RemoteConnectErrorKind::AuthorityRevoked => Self::GrantRequired,
                RemoteConnectErrorKind::Cancelled => Self::SourceChanged,
                _ => Self::Unavailable,
            };
        }
        Self::Unavailable
    }
}

impl From<TerminalError> for MobileTerminalError {
    fn from(error: TerminalError) -> Self {
        match error {
            TerminalError::Refused(code) => refusal(code),
            TerminalError::Disconnected(TerminalDisconnect::Denied) => Self::GrantRequired,
            TerminalError::OutcomeUnknown(_) => Self::Unknown,
            TerminalError::Disconnected(_) => Self::Unavailable,
            TerminalError::ForeignSource => Self::IdentityChanged,
            TerminalError::Pending => Self::Busy,
            _ => Self::Invalid,
        }
    }
}

fn refusal(code: TerminalRefusal) -> MobileTerminalError {
    use MobileTerminalError as E;
    match code {
        TerminalRefusal::Denied => E::GrantRequired,
        TerminalRefusal::Unavailable => E::Unavailable,
        TerminalRefusal::Busy | TerminalRefusal::Backpressure => E::Busy,
        TerminalRefusal::Stale | TerminalRefusal::NotFound => E::Stale,
        TerminalRefusal::DirectoryUnavailable => E::DirectoryUnavailable,
        TerminalRefusal::UpdateRequired => E::UpdateRequired,
        _ => E::Invalid,
    }
}

#[derive(Clone, Eq, PartialEq, uniffi::Record)]
pub struct MobileTerminalProfile {
    pub id: String,
    pub account: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, uniffi::Record)]
#[serde(deny_unknown_fields)]
pub struct MobileTerminalReceipt {
    pub request_id: String,
    pub node_id: String,
    pub profile: String,
    pub account: String,
    pub rows: u16,
    pub cols: u16,
    /// The chosen start folder. Absent in old records and for an ordinary open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default = None)]
    pub start_directory: Option<String>,
}

#[derive(Clone, Copy, Eq, PartialEq, uniffi::Enum)]
pub enum MobileTerminalPhase {
    Attached,
    Detached,
    Closing,
    Exited,
    Revoked,
    Lost,
    Unknown,
}

#[derive(Clone, uniffi::Record)]
pub struct MobileTerminalStatus {
    pub request_id: String,
    pub node_id: String,
    pub account: String,
    pub profile: String,
    pub terminal_id: String,
    pub writer_epoch: u64,
    pub phase: MobileTerminalPhase,
    pub rows: u16,
    pub cols: u16,
    pub input_offset: u64,
    pub output_start: u64,
    pub output_end: u64,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    /// Known only from this phone's own receipt. None means unknown, not the
    /// home folder.
    #[uniffi(default = None)]
    pub start_directory: Option<String>,
}

fn status(
    node_id: &str,
    account: &str,
    snapshot: &TerminalSnapshot,
    start_directory: Option<&str>,
) -> MobileTerminalStatus {
    let size = snapshot.size();
    MobileTerminalStatus {
        request_id: snapshot.open_request_id().into(),
        node_id: node_id.into(),
        account: account.into(),
        profile: snapshot.profile().into(),
        terminal_id: snapshot.terminal().id().into(),
        writer_epoch: snapshot.terminal().epoch(),
        rows: size.rows,
        cols: size.cols,
        phase: match snapshot.state() {
            TerminalState::Attached => MobileTerminalPhase::Attached,
            TerminalState::Detached => MobileTerminalPhase::Detached,
            TerminalState::Closing => MobileTerminalPhase::Closing,
            TerminalState::Exited => MobileTerminalPhase::Exited,
            TerminalState::Revoked => MobileTerminalPhase::Revoked,
            TerminalState::Lost => MobileTerminalPhase::Lost,
            _ => MobileTerminalPhase::Unknown,
        },
        input_offset: snapshot.input_offset(),
        output_start: snapshot.output_start(),
        output_end: snapshot.output_end(),
        exit_code: snapshot.exit_code(),
        signal: snapshot.signal(),
        start_directory: start_directory.map(str::to_owned),
    }
}

/// The start folder this phone saved for exactly this opened terminal.
fn saved_directory(
    saved: &[MobileTerminalReceipt],
    request_id: &str,
    profile: &str,
) -> Option<String> {
    saved
        .iter()
        .find(|receipt| receipt.request_id == request_id && receipt.profile == profile)?
        .start_directory
        .clone()
}

fn dimensions(rows: u16, cols: u16) -> Result<TerminalSize> {
    if !(1..=MAX_ROWS).contains(&rows) || !(1..=MAX_COLS).contains(&cols) {
        return Err(MobileTerminalError::Invalid);
    }
    Ok(TerminalSize { rows, cols })
}

#[derive(uniffi::Object)]
pub struct MobileTerminalSource {
    runtime: Handle,
    dialer: Dialer,
    target: ValidatedProfile,
    route: OptionalOnionRoute,
    #[cfg(all(unix, feature = "android-vpn"))]
    managed: bool,
    client: TerminalClient,
    receipts: Receipts,
    link_stop: CancellationToken,
    visit_stop: CancellationToken,
    windows: Arc<Semaphore>,
}

#[uniffi::export]
impl MobileCore {
    pub fn remote_terminal_source(
        &self,
        anchor: ServerProfile,
        target: ServerProfile,
        private_directory: String,
    ) -> Result<Arc<MobileTerminalSource>> {
        let anchor =
            ValidatedProfile::new(anchor).map_err(|_| MobileTerminalError::IdentityChanged)?;
        let target =
            ValidatedProfile::new(target).map_err(|_| MobileTerminalError::IdentityChanged)?;
        if anchor.onion.is_none() || target.onion.is_none() {
            return Err(MobileTerminalError::OnionRequired);
        }
        if target.expected_node == *self.local.node_id() {
            return Err(MobileTerminalError::IdentityChanged);
        }
        let link_stop = {
            let state = self.shared.state();
            if state.phase != crate::ConnectionPhase::Connected
                || state.route != Some(ConnectionRoute::Onion)
            {
                return Err(MobileTerminalError::OnionRequired);
            }
            if !state
                .profile
                .as_ref()
                .is_some_and(|p| p.same_route_authority(&anchor))
            {
                return Err(MobileTerminalError::SourceChanged);
            }
            state
                .active()
                .map_err(|_| MobileTerminalError::SourceChanged)?
                .stop
                .clone()
        };
        let route = self.shared.dialer.auxiliary_onion_route(&anchor)?;
        let profile = ConnectionProfile::from_json(&serde_json::json!({
            "version": target.profile.version, "label": target.profile.label, "server_node_id": target.profile.server_node_id,
            "server_public_key_hex": target.profile.server_public_key_hex, "onion": target.profile.onion,
        }).to_string()).map_err(|_| MobileTerminalError::IdentityChanged)?;
        let fingerprint = |key| {
            node_key_fingerprint(key)
                .map(hex::encode)
                .ok_or(MobileTerminalError::IdentityChanged)
        };
        let scope = Scope {
            server: profile.node_id().into(),
            server_pin: fingerprint(profile.public_key())?,
            caller: self.local.node_id().as_str().into(),
            caller_pin: fingerprint(&self.local.identity.public_key)?,
            enrollment: None,
        };
        let client =
            NodeContext::from_transport_node(self.local.clone(), std::slice::from_ref(&profile))?
                .terminal(&profile)?;
        #[cfg(all(unix, feature = "android-vpn"))]
        let (client, managed, scope) = match self.shared.dialer.managed_for(&target, &self.local) {
            Some(mounted) => {
                self.shared.dialer.bind_managed(&anchor, &mounted)?;
                let scope = Scope {
                    enrollment: Some(mounted.owner.enrollment_digest()),
                    ..scope
                };
                (
                    client.with_managed_rollover(mounted.owner.clone())?,
                    true,
                    scope,
                )
            }
            None => (client, false, scope),
        };
        let source = Arc::new(MobileTerminalSource {
            runtime: self
                .runtime
                .as_ref()
                .ok_or(MobileTerminalError::Unavailable)?
                .handle()
                .clone(),
            dialer: self.shared.dialer.clone(),
            target,
            route,
            #[cfg(all(unix, feature = "android-vpn"))]
            managed,
            client,
            receipts: Receipts::new(PathBuf::from(private_directory), scope)?,
            link_stop,
            visit_stop: CancellationToken::new(),
            windows: self
                .shared
                .remote_terminal_windows
                .get_or_init(|| Arc::new(Semaphore::new(4)))
                .clone(),
        });
        source.require_live()?;
        Ok(source)
    }
}

impl MobileTerminalSource {
    fn require_live(&self) -> Result<()> {
        if self.link_stop.is_cancelled()
            || self.visit_stop.is_cancelled()
            || self.route.lifetime.is_retired()
        {
            return Err(MobileTerminalError::SourceChanged);
        }
        Ok(())
    }

    async fn retired(&self) {
        tokio::select! { biased;
            () = self.link_stop.cancelled() => {},
            () = self.visit_stop.cancelled() => {},
            () = self.route.lifetime.retired() => {},
        }
    }

    async fn live<T>(
        &self,
        retired: MobileTerminalError,
        operation: impl Future<Output = T>,
    ) -> Result<T> {
        tokio::select! { biased;
            () = self.retired() => Err(retired),
            result = operation => Ok(result),
        }
    }

    async fn connected(&self) -> Result<TerminalConnection> {
        self.require_live()?;
        let connection = self
            .live(MobileTerminalError::SourceChanged, async {
                #[cfg(all(unix, feature = "android-vpn"))]
                if self.managed {
                    let deadline = tokio::time::Instant::now() + super::route::ONION_DIAL_TIMEOUT;
                    return Box::pin(
                        self.client
                            .connect_managed_before(deadline, &self.visit_stop),
                    )
                    .await
                    .map_err(MobileTerminalError::from);
                }
                let stream = self.dialer.dial_terminal(&self.route, &self.target).await?;
                self.client
                    .connect_over(
                        stream,
                        &super::route::onion_transport_options(),
                        &self.visit_stop,
                    )
                    .await
                    .map_err(MobileTerminalError::from)
            })
            .await??;
        self.require_live()?;
        if connection.node_id() != self.client.node_id() {
            return Err(MobileTerminalError::IdentityChanged);
        }
        Ok(connection)
    }

    fn account<'a>(&self, connection: &'a TerminalConnection, profile: &str) -> Option<&'a str> {
        connection
            .profiles()
            .iter()
            .find(|row| row.id == profile)
            .map(|row| row.account.as_str())
    }

    fn require_account(
        &self,
        connection: &TerminalConnection,
        profile: &str,
        account: &str,
    ) -> Result<()> {
        if self.account(connection, profile) != Some(account) {
            return Err(MobileTerminalError::ProfileChanged);
        }
        Ok(())
    }

    fn reserve_window(&self) -> Result<OwnedSemaphorePermit> {
        self.windows
            .clone()
            .try_acquire_owned()
            .map_err(|_| MobileTerminalError::Busy)
    }
}

#[uniffi::export]
impl MobileTerminalSource {
    pub fn retire(&self) {
        self.visit_stop.cancel();
    }
    /// Opaque equality key for automatic reattachment. Both caller and
    /// server pins plus the enrollment remain stable across a signed move.
    pub fn recovery_scope(&self) -> String {
        self.receipts.recovery_scope.to_string()
    }
    pub fn is_current(&self) -> bool {
        self.require_live().is_ok()
    }
    pub async fn await_retired(self: Arc<Self>) {
        self.retired().await;
    }

    pub async fn receipts(self: Arc<Self>) -> Result<Vec<MobileTerminalReceipt>> {
        let source = self.clone();
        on_runtime(&self.runtime, async move {
            source.require_live()?;
            let receipts = source.receipts.list()?;
            source.require_live()?;
            Ok(receipts)
        })
        .await
    }

    pub async fn directory(self: Arc<Self>) -> Result<Arc<MobileTerminalDirectory>> {
        let source = self.clone();
        on_runtime(&self.runtime, async move {
            let mut connection = source.connected().await?;
            let profiles = connection
                .profiles()
                .iter()
                .map(|p| MobileTerminalProfile {
                    id: p.id.clone(),
                    account: p.account.clone(),
                })
                .collect();
            let sessions = source
                .live(MobileTerminalError::SourceChanged, async {
                    connection.begin_list().await?;
                    match connection.next_event().await? {
                        TerminalEvent::Listed(sessions) => Ok(sessions),
                        TerminalEvent::Refused(code) => Err(refusal(code)),
                        _ => Err(MobileTerminalError::Unavailable),
                    }
                })
                .await??;
            source.require_live()?;
            // A storage error must not hide the sessions. Their folders are then unknown.
            let saved = source.receipts.list().unwrap_or_default();
            let choices = sessions
                .into_iter()
                .filter_map(|snapshot| {
                    let account = source.account(&connection, snapshot.profile())?.to_owned();
                    let start_directory =
                        saved_directory(&saved, snapshot.open_request_id(), snapshot.profile());
                    Some(Arc::new(MobileTerminalChoice {
                        source: source.clone(),
                        account,
                        snapshot,
                        start_directory,
                    }))
                })
                .collect();
            Ok(Arc::new(MobileTerminalDirectory {
                source,
                profiles,
                choices,
                supports_directory: connection.supports_directory(),
            }))
        })
        .await
    }
}

async fn on_runtime<T: Send + 'static>(
    runtime: &Handle,
    operation: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    AbortOnDropHandle::new(runtime.spawn(operation))
        .await
        .map_err(|_| MobileTerminalError::Unavailable)?
}

#[derive(uniffi::Object)]
pub struct MobileTerminalDirectory {
    source: Arc<MobileTerminalSource>,
    profiles: Vec<MobileTerminalProfile>,
    choices: Vec<Arc<MobileTerminalChoice>>,
    supports_directory: bool,
}

#[uniffi::export]
impl MobileTerminalDirectory {
    pub fn profiles(&self) -> Vec<MobileTerminalProfile> {
        self.profiles.clone()
    }
    pub fn choices(&self) -> Vec<Arc<MobileTerminalChoice>> {
        self.choices.clone()
    }
    /// Whether this host can start a terminal in a chosen folder.
    pub fn supports_directory(&self) -> bool {
        self.supports_directory
    }

    pub fn prepare_open(
        &self,
        profile_id: String,
        rows: u16,
        cols: u16,
    ) -> Result<Arc<MobileTerminalOpen>> {
        self.prepare(&profile_id, rows, cols, None)
    }

    /// Like `prepare_open`, but starts in this absolute folder on the host.
    /// An older host gives `UpdateRequired`. The folder is never dropped.
    pub fn prepare_open_in(
        &self,
        profile_id: String,
        rows: u16,
        cols: u16,
        directory: String,
    ) -> Result<Arc<MobileTerminalOpen>> {
        self.prepare(&profile_id, rows, cols, Some(directory))
    }
}

impl MobileTerminalDirectory {
    fn prepare(
        &self,
        profile_id: &str,
        rows: u16,
        cols: u16,
        start_directory: Option<String>,
    ) -> Result<Arc<MobileTerminalOpen>> {
        self.source.require_live()?;
        if start_directory.is_some() && !self.supports_directory {
            return Err(MobileTerminalError::UpdateRequired);
        }
        let profile = self
            .profiles
            .iter()
            .find(|profile| profile.id == profile_id)
            .ok_or(MobileTerminalError::ProfileChanged)?;
        let mut intent = self
            .source
            .client
            .prepare_open(&profile.id, dimensions(rows, cols)?)?;
        if let Some(directory) = &start_directory {
            intent = intent.with_directory(directory)?;
        }
        let receipt = MobileTerminalReceipt {
            request_id: intent.request_id().into(),
            node_id: self.source.client.node_id().into(),
            profile: profile.id.clone(),
            account: profile.account.clone(),
            rows,
            cols,
            start_directory,
        };
        Ok(Arc::new(MobileTerminalOpen {
            source: self.source.clone(),
            receipt,
            intent: Mutex::new(Some(intent)),
        }))
    }
}

#[derive(uniffi::Object)]
pub struct MobileTerminalOpen {
    source: Arc<MobileTerminalSource>,
    receipt: MobileTerminalReceipt,
    intent: Mutex<Option<TerminalOpenIntent>>,
}

#[derive(uniffi::Record)]
pub struct MobileTerminalStart {
    pub status: MobileTerminalStatus,
    pub window: Option<Arc<MobileTerminalWindow>>,
}

#[uniffi::export]
impl MobileTerminalOpen {
    pub fn receipt(&self) -> MobileTerminalReceipt {
        self.receipt.clone()
    }

    pub async fn start(self: Arc<Self>) -> Result<MobileTerminalStart> {
        let plan = self.clone();
        on_runtime(&self.source.runtime, async move {
            let source = &plan.source;
            let mut intent = plan
                .intent
                .try_lock()
                .map_err(|_| MobileTerminalError::Busy)?
                .take()
                .ok_or(MobileTerminalError::Invalid)?;
            let slot = source.reserve_window()?;
            let mut connection = source.connected().await?;
            source.require_account(&connection, &plan.receipt.profile, &plan.receipt.account)?;
            // This fresh connection can reach an older host than the directory did.
            if plan.receipt.start_directory.is_some() && !connection.supports_directory() {
                return Err(MobileTerminalError::UpdateRequired);
            }
            source.require_live()?;
            source
                .receipts
                .save_before(&plan.receipt, || source.require_live())??;
            let event = source
                .live(MobileTerminalError::Unknown, async {
                    connection.begin_open(&mut intent).await?;
                    connection.next_event().await
                })
                .await??;
            source
                .require_live()
                .map_err(|_| MobileTerminalError::Unknown)?;
            let (snapshot, attached) = match event {
                TerminalEvent::Opened(snapshot) => (snapshot, true),
                TerminalEvent::OpenReceipt(snapshot) => (snapshot, false),
                TerminalEvent::Refused(code) => return Err(refusal(code)),
                _ => return Err(MobileTerminalError::Unknown),
            };
            if snapshot.open_request_id() != plan.receipt.request_id
                || snapshot.profile() != plan.receipt.profile
            {
                return Err(MobileTerminalError::Unknown);
            }
            let observed = status(
                source.client.node_id(),
                &plan.receipt.account,
                &snapshot,
                plan.receipt.start_directory.as_deref(),
            );
            let window = if attached {
                Some(MobileTerminalWindow::spawn(
                    source.clone(),
                    connection,
                    snapshot.terminal().clone(),
                    observed.clone(),
                    0,
                    slot,
                )?)
            } else {
                None
            };
            Ok(MobileTerminalStart {
                status: observed,
                window,
            })
        })
        .await
    }
}

#[derive(uniffi::Object)]
pub struct MobileTerminalChoice {
    source: Arc<MobileTerminalSource>,
    snapshot: TerminalSnapshot,
    account: String,
    start_directory: Option<String>,
}

#[uniffi::export]
impl MobileTerminalChoice {
    pub fn observed(&self) -> MobileTerminalStatus {
        self.status_of(&self.snapshot)
    }

    pub async fn attach(self: Arc<Self>) -> Result<Arc<MobileTerminalWindow>> {
        let selected = self.clone();
        on_runtime(&self.source.runtime, async move {
            let source = &selected.source;
            let slot = source.reserve_window()?;
            let mut connection = source.connected().await?;
            source.require_account(&connection, selected.snapshot.profile(), &selected.account)?;
            // Each window starts with a fresh VT parser and needs the retained prefix.
            let offset = selected.snapshot.output_start();
            let size = selected.snapshot.size();
            dimensions(size.rows, size.cols)?;
            let event = source
                .live(MobileTerminalError::Unknown, async {
                    connection
                        .begin_attach(selected.snapshot.terminal(), offset)
                        .await?;
                    connection.next_event().await
                })
                .await??;
            source
                .require_live()
                .map_err(|_| MobileTerminalError::Unknown)?;
            match event {
                TerminalEvent::Attached(snapshot) if selected.same_terminal(&snapshot) => {
                    MobileTerminalWindow::spawn(
                        source.clone(),
                        connection,
                        snapshot.terminal().clone(),
                        selected.status_of(&snapshot),
                        offset,
                        slot,
                    )
                    .map_err(|_| MobileTerminalError::Unknown)
                }
                TerminalEvent::Refused(code) => Err(refusal(code)),
                _ => Err(MobileTerminalError::Unknown),
            }
        })
        .await
    }

    pub async fn lookup(self: Arc<Self>) -> Result<MobileTerminalStatus> {
        self.admin(false).await
    }
    pub async fn close_remote(self: Arc<Self>) -> Result<MobileTerminalStatus> {
        self.admin(true).await
    }
}

impl MobileTerminalChoice {
    fn status_of(&self, snapshot: &TerminalSnapshot) -> MobileTerminalStatus {
        status(
            self.source.client.node_id(),
            &self.account,
            snapshot,
            self.start_directory.as_deref(),
        )
    }

    fn same_terminal(&self, snapshot: &TerminalSnapshot) -> bool {
        snapshot.terminal().id() == self.snapshot.terminal().id()
            && snapshot.open_request_id() == self.snapshot.open_request_id()
            && snapshot.profile() == self.snapshot.profile()
    }

    async fn admin(self: &Arc<Self>, close: bool) -> Result<MobileTerminalStatus> {
        let selected = self.clone();
        on_runtime(&self.source.runtime, async move {
            let source = &selected.source;
            let mut connection = source.connected().await?;
            source.require_account(&connection, selected.snapshot.profile(), &selected.account)?;
            let retired = if close {
                MobileTerminalError::Unknown
            } else {
                MobileTerminalError::SourceChanged
            };
            let event = source
                .live(retired, async {
                    if close {
                        connection.begin_close(selected.snapshot.terminal()).await?;
                    } else {
                        connection
                            .begin_status(selected.snapshot.terminal())
                            .await?;
                    }
                    connection.next_event().await
                })
                .await??;
            source.require_live().map_err(|_| retired)?;
            match event {
                TerminalEvent::Status(snapshot) if selected.same_terminal(&snapshot) => {
                    Ok(selected.status_of(&snapshot))
                }
                TerminalEvent::Refused(code) => Err(refusal(code)),
                _ => Err(MobileTerminalError::Unknown),
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_folder_refusals_have_their_own_errors() {
        assert_eq!(
            refusal(TerminalRefusal::DirectoryUnavailable),
            MobileTerminalError::DirectoryUnavailable
        );
        assert_eq!(
            refusal(TerminalRefusal::UpdateRequired),
            MobileTerminalError::UpdateRequired
        );
    }

    #[test]
    fn a_saved_folder_belongs_to_exactly_one_opened_terminal() {
        let receipt = |id: &str, profile: &str, folder: Option<&str>| MobileTerminalReceipt {
            request_id: id.into(),
            node_id: "server".into(),
            profile: profile.into(),
            account: "nonroot".into(),
            rows: 24,
            cols: 80,
            start_directory: folder.map(Into::into),
        };
        let saved = [
            receipt("first", "ops", Some("/srv/first")),
            receipt("second", "ops", Some("/srv/second")),
            receipt("old", "ops", None),
        ];
        assert_eq!(
            saved_directory(&saved, "second", "ops").as_deref(),
            Some("/srv/second")
        );
        for (id, profile) in [("second", "other"), ("old", "ops"), ("foreign", "ops")] {
            assert_eq!(saved_directory(&saved, id, profile), None);
        }
        assert_eq!(saved_directory(&[], "first", "ops"), None);
    }

    #[test]
    fn remote_terminal_requires_an_existing_onion_owner() {
        let mobile = MobileCore::new(vec![7; 32], "Phone".into()).unwrap();
        let profile = ServerProfile {
            version: 1,
            label: "Lab".into(),
            endpoint: "127.0.0.1:8000".into(),
            server_node_id: "server-a".into(),
            server_public_key_hex: "11".repeat(1952),
            onion: Some(
                "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".into(),
            ),
            admin_url: None,
            owner_status_hub: None,
        };
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            mobile
                .remote_terminal_source(
                    profile.clone(),
                    profile,
                    dir.path().to_str().unwrap().into()
                )
                .err(),
            Some(MobileTerminalError::OnionRequired)
        );
        assert!(mobile.status().tor.is_none());
    }
}
