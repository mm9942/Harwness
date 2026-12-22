//! Dedicated DoD observation and exact, human-confirmed triage replies.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use harw_protocol::session_wire::features;
use harw_protocol::{ClientCaps, PortError, PortFuture, SessionPort};
use harw_protocol::{channel::ClientChannel, dod as wire};
#[cfg(feature = "dod-shared-carrier")]
use harw_session_remote::OnionConnector;
use harw_session_remote::{
    ConnectCancellation, ConnectOptions, RemotePort, rollover::MountedRollover,
};
use tokio::sync::Mutex;

use crate::{ConnectionProfile, NodeContext, RolloverError};

mod overview;
mod types;
mod wake;
pub use overview::DodOverviewSource;
pub use types::*;
pub use wake::DodWakeState;

const RPC_TIMEOUT: Duration = Duration::from_secs(12);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(240);
const MAX_VIEW_AGE: Duration = Duration::from_secs(30);

const FEATURES: &[&str] = &[
    features::DOD_READ_V1,
    features::DOD_INBOX_V1,
    features::DOD_INBOX_PAGES_V1,
    features::DOD_ASSIGNED_V1,
    features::DOD_ASSIGNED_DETAIL_V1,
    features::DOD_ANSWER_V1,
    features::DOD_ANSWER_RECEIPT_V1,
    features::DOD_VERDICTS_V1,
    features::DOD_FEED_V1,
];

/// Identity of one authenticated DoD visit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DodSourceIdentity(harw_types::SessionId);

enum Carrier {
    Context(NodeContext),
    #[cfg(feature = "dod-shared-carrier")]
    Pinned(OnionConnector),
    Managed(Arc<MountedRollover>),
}

struct DodSocket {
    port: RemotePort,
    isolated: bool,
}

impl std::ops::Deref for DodSocket {
    type Target = RemotePort;

    fn deref(&self) -> &RemotePort {
        &self.port
    }
}

impl Drop for DodSocket {
    fn drop(&mut self) {
        if self.isolated {
            self.port.connection().abort_transport();
        }
    }
}

/// Independent observe-only DoD connections to one enrolled, pinned source.
pub struct DodClient {
    profile: ConnectionProfile,
    carrier: Carrier,
    caller: String,
    visit: DodSourceIdentity,
    stop: ConnectCancellation,
    active: Mutex<()>,
    wake_active: Mutex<()>,
}

impl DodClient {
    pub(crate) fn new(profile: ConnectionProfile, context: NodeContext) -> Self {
        let caller = harw_types::ContentDigest::of(&context.rollover_identity().public_key);
        Self::with_carrier(profile, Carrier::Context(context), caller)
    }

    /// Internal desktop composition with the actual retained authenticated
    /// connector of a pinned enrollment. This still dials and negotiates DoD
    /// independently through that connector's own signer and trust store.
    #[cfg(feature = "dod-shared-carrier")]
    #[doc(hidden)]
    pub fn from_pinned_connector(
        profile: impl Into<ConnectionProfile>,
        connector: OnionConnector,
    ) -> Self {
        let caller = connector.caller_key_digest();
        Self::with_carrier(profile.into(), Carrier::Pinned(connector), caller)
    }

    /// Use the exact managed journal while preserving DoD's enrolled source
    /// and original request IDs for receipt reconciliation.
    pub fn from_managed_rollover(
        profile: impl Into<ConnectionProfile>,
        owner: Arc<MountedRollover>,
    ) -> Result<Self, RolloverError> {
        let profile = profile.into();
        if !owner.matches_profile(&profile.0) {
            return Err(crate::RolloverError::Scope);
        }
        let caller = owner.recipient_key_digest();
        Ok(Self::with_carrier(profile, Carrier::Managed(owner), caller))
    }

    fn with_carrier(
        profile: ConnectionProfile,
        carrier: Carrier,
        caller: harw_types::ContentDigest,
    ) -> Self {
        Self {
            profile,
            carrier,
            caller: caller.to_string(),
            visit: DodSourceIdentity(harw_types::SessionId::new()),
            stop: ConnectCancellation::new(),
            active: Mutex::new(()),
            wake_active: Mutex::new(()),
        }
    }

    /// Pinned alias or profile label selected by the operator.
    #[must_use]
    pub fn label(&self) -> &str {
        self.profile.label()
    }

    /// Expected node authenticated by every dedicated DoD handshake.
    #[must_use]
    pub fn node_id(&self) -> &str {
        self.profile.node_id()
    }

    /// Retire this view and any in-flight DoD request. Other sockets are independent.
    pub fn retire(&self) {
        self.stop.cancel();
        if let Carrier::Managed(owner) = &self.carrier {
            owner.retire_visit(ClientChannel::Dod, self.purpose(), &dod_options());
            owner.retire_visit(ClientChannel::Dod, self.purpose(), &overview::options());
            owner.retire_visit(ClientChannel::DodAction, self.purpose(), &action_options());
        }
    }

    /// Read bounded findings, coverage, advisory verdicts and the inbox.
    /// A page cursor belongs to this client visit.
    ///
    /// # Errors
    /// Returns an error when the source, cursor, or optional DoD grant is unavailable.
    pub async fn read(&self, after: Option<&DodPageCursor>) -> Result<DodSnapshot, DodError> {
        if after.is_some_and(|page| page.visit != self.visit) {
            return Err(DodError::Stale);
        }
        let _active = self.active.try_lock().map_err(|_| DodError::Busy)?;
        let port = self.connect(ClientChannel::Dod).await?;
        let supports = |feature| has(&port, feature);
        if after.is_some() && !supports(features::DOD_INBOX_PAGES_V1) {
            return Err(DodError::Unavailable);
        }
        let cursor = after.map(|page| page.cursor.clone());
        let details = supports(features::DOD_INBOX_V1)
            && supports(features::DOD_ASSIGNED_V1)
            && supports(features::DOD_ASSIGNED_DETAIL_V1);
        let started = Instant::now();
        let reply = self
            .rpc(
                &port,
                port.dod_snapshot(wire::SnapshotRequest {
                    include_inbox: supports(features::DOD_INBOX_V1),
                    include_verdicts: supports(features::DOD_VERDICTS_V1),
                    include_assigned_details: details,
                    question_after: cursor.clone(),
                    ..Default::default()
                }),
            )
            .await?;
        let paged = supports(features::DOD_INBOX_PAGES_V1);
        let caller = (supports(features::DOD_ANSWER_V1)
            && supports(features::DOD_INBOX_V1)
            && (paged || supports(features::DOD_ANSWER_RECEIPT_V1)))
        .then_some(self.caller.as_str());
        let mut snapshot = DodSnapshot::from_wire(reply, &self.visit, cursor, caller, paged);
        snapshot.assignments_supported = supports(features::DOD_ASSIGNED_V1);
        snapshot.assignment_details_supported = details;
        snapshot.bind_observation(started, self.stop.clone());
        Ok(snapshot)
    }

    /// Read only assigned occurrences on this visit. This never falls back
    /// to the ordinary inbox, feed, or verdict list. The result cannot prepare
    /// an answer, even if a separate decision grant is installed.
    ///
    /// # Errors
    /// Returns an error when the negotiated projection or visit is unavailable.
    pub async fn read_assignments(&self) -> Result<DodSnapshot, DodError> {
        let _active = self.active.try_lock().map_err(|_| DodError::Busy)?;
        let port = self.connect(ClientChannel::Dod).await?;
        if !has(&port, features::DOD_ASSIGNED_V1) || !has(&port, features::DOD_INBOX_V1) {
            return Err(DodError::Unavailable);
        }
        // An older host refuses the unknown field, so it gets the plain query.
        let details = has(&port, features::DOD_ASSIGNED_DETAIL_V1);
        let request = if details {
            wire::SnapshotRequest::assigned_details()
        } else {
            wire::SnapshotRequest::assigned()
        };
        let started = Instant::now();
        let reply = self.rpc(&port, port.dod_snapshot(request)).await?;
        let mut snapshot = DodSnapshot::from_wire(reply, &self.visit, None, None, false);
        snapshot.assignments_supported = true;
        snapshot.assignment_details_supported = details;
        snapshot.bind_observation(started, self.stop.clone());
        Ok(snapshot)
    }

    /// Prepare a single typed triage answer to an exact question from this client.
    /// The caller obtains human confirmation for this intent before submitting it.
    ///
    /// # Errors
    /// Returns an error if the question is stale, foreign, or unavailable for answering.
    pub fn prepare_answer(
        &self,
        question: &DodQuestion,
        choice: DodChoice,
    ) -> Result<DodAnswerIntent, DodError> {
        if self.stop.is_cancelled()
            || question.visit != self.visit
            || question.received.elapsed() >= question.lifetime
            || question.retirement.is_cancelled()
        {
            return Err(DodError::Stale);
        }
        let recipient = question.recipient.clone().ok_or(DodError::Denied)?;
        let request = wire::AnswerRequest {
            request_id: harw_types::SessionId::new().as_str().to_owned(),
            ticket: question.row.ticket.clone(),
            answer: choice.to_wire(),
        };
        request.validate().map_err(|_| DodError::Invalid)?;
        Ok(DodAnswerIntent {
            visit: self.visit.clone(),
            received: question.received,
            lifetime: question.lifetime,
            page: question.after.clone(),
            recovery: DodRecovery {
                node: self.node_id().to_owned(),
                pin: self.pin(),
                route: self.route(),
                recipient,
                caller: Some(self.caller.clone()),
                request,
            },
        })
    }

    /// Dispatch one confirmed answer after saving its exact recovery metadata.
    /// Any failure after dispatch leaves that saved request for lookup.
    ///
    /// # Errors
    /// Validation and persistence errors stop dispatch. An ambiguous reply
    /// yields an unknown outcome and must be reconciled by receipt lookup.
    pub async fn answer<F, Saved>(
        &self,
        intent: DodAnswerIntent,
        save: F,
    ) -> Result<DodReceipt, DodError>
    where
        F: FnOnce(DodRecovery) -> Saved + Send,
        Saved: Future<Output = Result<(), String>> + Send,
    {
        if intent.visit != self.visit
            || intent.recovery.caller.as_deref() != Some(self.caller.as_str())
            || intent.received.elapsed() >= intent.lifetime
        {
            return Err(DodError::Stale);
        }
        let _active = self.active.try_lock().map_err(|_| DodError::Busy)?;
        let port = self.connect(ClientChannel::DodAction).await?;
        require_receipts(&port)?;
        let paged = has(&port, features::DOD_INBOX_PAGES_V1);
        if intent.page.is_some() && !paged {
            return Err(DodError::Stale);
        }
        // Refresh the exact row and actor on the same socket that will
        // carry the answer. A different page epoch or revoked grant refuses it.
        let started = Instant::now();
        let fresh = self
            .rpc(
                &port,
                port.dod_snapshot(wire::SnapshotRequest {
                    include_inbox: true,
                    question_after: intent.page,
                    ..Default::default()
                }),
            )
            .await?;
        let saved = intent.recovery;
        let current = || {
            intent.received.elapsed() < intent.lifetime
                && eligible_at(&fresh, &saved, paged, started.elapsed())
        };
        if !current() {
            return Err(DodError::Stale);
        }
        let persist = async {
            tokio::select! {
                biased;
                () = self.stop.cancelled() => return Err(DodError::Retired),
                result = save(saved.clone()) => result.map_err(DodError::Storage)?,
            }
            if self.stop.is_cancelled() {
                return Err(DodError::Retired);
            }
            if !current() {
                return Err(DodError::Stale);
            }
            Ok(())
        };
        persist_then_dispatch(persist, async {
            if !current() || self.stop.is_cancelled() {
                return Err(DodError::Stale);
            }
            let response = self
                .rpc(&port, port.dod_answer(saved.request.clone()))
                .await;
            answer_outcome(&self.visit, &saved, response)
        })
        .await
    }

    /// Look up the exact saved reply using the original pinned node and recipient.
    /// Absence is inconclusive. This method never sends an answer.
    ///
    /// # Errors
    /// Returns an error if the binding or the exact retained receipt is unavailable.
    pub async fn lookup(&self, saved: &DodRecovery) -> Result<Option<DodReceipt>, DodError> {
        // The original paged format stored only the pinned locator and grant
        // actor. Its scope must still be authenticated by a fresh DoD read.
        let legacy_actor = saved.caller.is_none() && saved.recipient != self.caller;
        if saved.node != self.node_id()
            || saved.pin != self.pin()
            || (saved.route != self.route()
                && !(legacy_actor && saved.route == self.locator_digest()))
            || saved
                .caller
                .as_ref()
                .is_some_and(|caller| caller != &self.caller)
        {
            return Err(DodError::Stale);
        }
        let _active = self.active.try_lock().map_err(|_| DodError::Busy)?;
        let port = self.connect(ClientChannel::DodAction).await?;
        require_receipts(&port)?;
        let paged = has(&port, features::DOD_INBOX_PAGES_V1);
        let dedicated = has(&port, features::DOD_ANSWER_RECEIPT_V1);
        if !paged && saved.recipient != self.caller {
            return Err(DodError::Stale);
        }
        if dedicated && saved.recipient == self.caller {
            let receipt = self
                .rpc(&port, port.dod_answer_receipt(saved.request.clone()))
                .await?;
            return self.exact_receipt(saved, receipt);
        }
        let preflight = self
            .rpc(
                &port,
                port.dod_snapshot(wire::SnapshotRequest {
                    include_inbox: true,
                    ..Default::default()
                }),
            )
            .await?;
        if !recipient_matches(&preflight, saved) {
            return Err(DodError::Denied);
        }
        if dedicated {
            let receipt = self
                .rpc(&port, port.dod_answer_receipt(saved.request.clone()))
                .await?;
            return self.exact_receipt(saved, receipt);
        }
        let reply = self
            .rpc(
                &port,
                port.dod_snapshot(wire::SnapshotRequest {
                    include_inbox: true,
                    receipt_request_id: Some(saved.request_id().to_owned()),
                    ..Default::default()
                }),
            )
            .await?;
        if !recipient_matches(&reply, saved) {
            return Err(DodError::Denied);
        }
        let page = reply.inbox.ok_or(DodError::Unavailable)?;
        self.exact_receipt(saved, page.receipt)
    }

    fn exact_receipt(
        &self,
        saved: &DodRecovery,
        receipt: Option<wire::AnswerReceipt>,
    ) -> Result<Option<DodReceipt>, DodError> {
        match receipt {
            Some(receipt) if receipt.request == saved.request => {
                Ok(Some(DodReceipt::from_wire(receipt, &self.visit)))
            }
            Some(_) => Err(DodError::Invalid),
            None => Ok(None),
        }
    }

    fn pin(&self) -> String {
        harw_types::ContentDigest::of(self.profile.public_key()).to_string()
    }

    fn route(&self) -> String {
        if let Carrier::Managed(owner) = &self.carrier {
            return owner.enrollment_digest().to_string();
        }
        self.locator_digest()
    }

    fn locator_digest(&self) -> String {
        let locator = self.profile.onion_address().unwrap_or_default();
        harw_types::ContentDigest::of(locator.as_bytes()).to_string()
    }

    fn purpose(&self) -> &[u8] {
        self.visit.0.as_str().as_bytes()
    }

    async fn connect(&self, channel: ClientChannel) -> Result<DodSocket, DodError> {
        let options = match channel {
            ClientChannel::Dod => dod_options(),
            ClientChannel::DodAction => action_options(),
            _ => return Err(DodError::Denied),
        };
        self.connect_with_options(channel, options).await
    }

    async fn connect_with_options(
        &self,
        channel: ClientChannel,
        options: ConnectOptions,
    ) -> Result<DodSocket, DodError> {
        let acquire = async {
            match &self.carrier {
                Carrier::Context(context) => {
                    let connector = context
                        .onion_connector()
                        .await
                        .map_err(|_| DodError::Unavailable)?;
                    self.connect_pinned(connector, channel, options).await
                }
                #[cfg(feature = "dod-shared-carrier")]
                Carrier::Pinned(connector) => {
                    self.connect_pinned(connector, channel, options).await
                }
                Carrier::Managed(owner) => {
                    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
                    owner
                        .synchronize_channel_before(deadline, &self.stop)
                        .await
                        .map_err(rollover_failure)?;
                    let connection = owner
                        .acquire_channel(channel, self.purpose(), options, deadline, &self.stop)
                        .await
                        .map_err(rollover_failure)?;
                    Ok(RemotePort::from_rollover(connection, owner.clone()))
                }
            }
        };
        let port = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Err(DodError::Retired),
            result = acquire => result?,
        };
        let port = DodSocket {
            port,
            isolated: !matches!(&self.carrier, Carrier::Managed(_)),
        };
        if port.connection().authenticated_node() != Some(self.profile.0.node_id())
            || port.connection().hello_ack().granted != ClientCaps::OBSERVE
        {
            return Err(DodError::Denied);
        }
        if !has(&port, features::DOD_READ_V1) {
            return Err(DodError::Unavailable);
        }
        Ok(port)
    }

    async fn connect_pinned(
        &self,
        connector: &harw_session_remote::OnionConnector,
        channel: ClientChannel,
        options: ConnectOptions,
    ) -> Result<RemotePort, DodError> {
        let connected = match channel {
            ClientChannel::Dod => {
                Box::pin(connector.connect_dod(&self.profile.0, options, &self.stop)).await
            }
            ClientChannel::DodAction => {
                Box::pin(connector.connect_dod_action(&self.profile.0, options, &self.stop)).await
            }
            _ => return Err(DodError::Denied),
        };
        connected.map(RemotePort::new).map_err(connect_failure)
    }

    async fn rpc<T>(&self, port: &RemotePort, request: PortFuture<'_, T>) -> Result<T, DodError> {
        let result = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Err(DodError::Retired),
            result = tokio::time::timeout(RPC_TIMEOUT, request) => result,
        };
        if port.connection().peer_revoked() {
            return Err(DodError::PeerRevoked);
        }
        if port.connection().route_retired() {
            return Err(DodError::Retired);
        }
        match result {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(PortError::Denied(_))) => Err(DodError::Denied),
            Ok(Err(PortError::Revoked)) => Err(DodError::PeerRevoked),
            Ok(Err(PortError::Busy(_))) => Err(DodError::Busy),
            Ok(Err(PortError::Protocol(_))) => Err(DodError::Invalid),
            Ok(Err(_)) | Err(_) => Err(DodError::Unavailable),
        }
    }
}

impl Drop for DodClient {
    fn drop(&mut self) {
        self.retire();
    }
}

fn dod_options() -> ConnectOptions {
    let mut options = ConnectOptions::new("Harwness DoD");
    options.requested_caps = Some(ClientCaps::OBSERVE);
    options.features = FEATURES
        .iter()
        .map(|feature| (*feature).to_owned())
        .collect();
    options
}

fn action_options() -> ConnectOptions {
    let mut options = ConnectOptions::new("Harwness DoD decision");
    options.requested_caps = Some(ClientCaps::OBSERVE);
    options.features = ClientChannel::DodAction
        .domain_features()
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    options
}

fn rollover_failure(error: RolloverError) -> DodError {
    match error {
        RolloverError::Connect(failure) => connect_failure(failure),
        RolloverError::Scope | RolloverError::Stale | RolloverError::Checkpoint => DodError::Stale,
        _ => DodError::Unavailable,
    }
}

fn connect_failure(failure: harw_session_remote::ConnectFailure) -> DodError {
    match failure.kind() {
        harw_session_remote::ConnectFailureKind::AuthorityDenied => DodError::Denied,
        harw_session_remote::ConnectFailureKind::AuthorityRevoked => DodError::PeerRevoked,
        harw_session_remote::ConnectFailureKind::PinMismatch => DodError::Stale,
        _ => DodError::Unavailable,
    }
}

fn has(port: &RemotePort, feature: &str) -> bool {
    port.connection()
        .hello_ack()
        .features
        .iter()
        .any(|name| name == feature)
}

fn require_receipts(port: &RemotePort) -> Result<(), DodError> {
    (has(port, features::DOD_INBOX_V1)
        && (has(port, features::DOD_INBOX_PAGES_V1) || has(port, features::DOD_ANSWER_RECEIPT_V1))
        && has(port, features::DOD_ANSWER_V1))
    .then_some(())
    .ok_or(DodError::Denied)
}

async fn persist_then_dispatch<T>(
    persist: impl Future<Output = Result<(), DodError>>,
    dispatch: impl Future<Output = Result<T, DodError>>,
) -> Result<T, DodError> {
    persist.await?;
    dispatch.await
}

fn recipient_matches(view: &wire::Snapshot, saved: &DodRecovery) -> bool {
    view.inbox
        .as_ref()
        .and_then(|inbox| inbox.answer_scope.as_deref())
        == Some(saved.recipient.as_str())
}

fn answer_outcome(
    source: &DodSourceIdentity,
    saved: &DodRecovery,
    response: Result<wire::AnswerReceipt, DodError>,
) -> Result<DodReceipt, DodError> {
    match response {
        Ok(receipt) if receipt.request == saved.request => {
            Ok(DodReceipt::from_wire(receipt, source))
        }
        result => Err(DodError::OutcomeUnknown {
            request_id: saved.request_id().to_owned(),
            peer_revoked: matches!(result, Err(DodError::PeerRevoked)),
        }),
    }
}

/// Budget all clocks from the beginning of the read. An older inbox,
/// near-expired publication or earlier ticket deadline shortens the visit.
fn question_lifetime(as_of: i64, inbox_at: i64, published: Option<i64>, expires: i64) -> Duration {
    let latest = as_of.max(inbox_at);
    let Some(written) = published.filter(|at| *at > 0 && *at <= as_of) else {
        return Duration::ZERO;
    };
    if as_of <= 0 || inbox_at <= 0 || expires <= latest {
        return Duration::ZERO;
    }
    let seconds = MAX_VIEW_AGE
        .as_secs()
        .saturating_sub(as_of.abs_diff(inbox_at))
        .min(harw_types::dod_health::MAX_HEALTH_AGE_SECS.saturating_sub(latest.abs_diff(written)))
        .min(latest.abs_diff(expires));
    Duration::from_secs(seconds)
}

#[cfg(test)]
fn eligible(view: &wire::Snapshot, saved: &DodRecovery, paged: bool) -> bool {
    eligible_at(view, saved, paged, Duration::ZERO)
}

fn eligible_at(view: &wire::Snapshot, saved: &DodRecovery, paged: bool, elapsed: Duration) -> bool {
    view.source == wire::ExportSource::System
        && view.installed
        && view.health == wire::ReadState::Readable
        && view.health_stale == Some(false)
        && view.inbox.as_ref().is_some_and(|inbox| {
            inbox.source_current
                && !inbox.question_gap
                && (if paged {
                    inbox.answer_scope.as_deref() == Some(saved.recipient.as_str())
                } else {
                    inbox.answer_scope.is_none()
                        && saved.caller.as_deref() == Some(saved.recipient.as_str())
                })
                && inbox.owner_epoch == saved.request.ticket.owner_epoch
                && inbox.questions.iter().any(|row| {
                    row.ticket == saved.request.ticket
                        && elapsed
                            < question_lifetime(
                                view.as_of_unix,
                                inbox.as_of_unix,
                                view.health_written_unix,
                                row.expires_unix,
                            )
                })
        })
}

/// DoD failure without exposing the underlying transport or bearer.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DodError {
    /// The dedicated stream or operation is unavailable.
    Unavailable,
    /// The optional DoD capability or the exact recipient is denied.
    Denied,
    /// An authenticated peer revocation close was received on this stream.
    PeerRevoked,
    /// Another DoD request is in flight.
    Busy,
    /// This visit is retired.
    Retired,
    /// The source, question, or confirmation is stale.
    Stale,
    /// The peer sent invalid data, or the recovery metadata is malformed.
    Invalid,
    /// The local durable receipt failed before dispatch.
    Storage(String),
    /// A registration change may have committed. Inspect before any new change.
    WakeOutcomeUnknown,
    /// The saved request requires receipt lookup after a dispatched answer.
    OutcomeUnknown {
        /// Original request ID for recovery.
        request_id: String,
        /// Whether the separate socket observed authenticated bearer revocation.
        peer_revoked: bool,
    },
}

impl fmt::Display for DodError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("DoD unavailable on this source"),
            Self::Denied => f.write_str("DoD grant or exact recipient denied"),
            Self::PeerRevoked => f.write_str("The authenticated DoD bearer was revoked"),
            Self::Busy => f.write_str("A DoD request is already in progress"),
            Self::Retired => f.write_str("The DoD visit was retired"),
            Self::Stale => {
                f.write_str("The DoD question, source, or confirmation changed. Refresh the inbox.")
            }
            Self::Invalid => f.write_str("Invalid DoD receipt or protocol data"),
            Self::Storage(detail) => {
                write!(f, "Could not durably save the triage answer. {detail}")
            }
            Self::WakeOutcomeUnknown => f.write_str(
                "DoD wake outcome unknown. Inspect the registration before changing it.",
            ),
            Self::OutcomeUnknown {
                request_id,
                peer_revoked,
            } => {
                let reason = if *peer_revoked {
                    " · authenticated DoD bearer revoked"
                } else {
                    ""
                };
                write!(
                    f,
                    "Triage answer outcome unknown · request {request_id}{reason}. Look up its receipt."
                )
            }
        }
    }
}

impl std::error::Error for DodError {}

#[cfg(test)]
mod tests {
    pub(super) mod assignments;
    mod observations;

    use serde_json::json;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn recovery() -> Result<DodRecovery, DodError> {
        DodRecovery::from_metadata(json!({
            "version": 1,
            "node": "pinned-node",
            "pin": "12".repeat(32),
            "route": "34".repeat(32),
            "recipient": "56".repeat(32),
            "request": {
                "request_id": harw_types::SessionId::new().as_str(),
                "ticket": {
                    "owner_epoch": harw_types::SessionId::new().as_str(),
                    "finding_id": harw_types::SessionId::new().as_str(),
                    "record_digest": "78".repeat(32),
                    "revision": 7,
                },
                "answer": "treat_normally",
            },
        }))
    }

    fn inbox(saved: &DodRecovery) -> Result<wire::Snapshot, serde_json::Error> {
        serde_json::from_value(json!({
            "as_of_unix": 50,
            "source": "system",
            "installed": true,
            "warden": "unknown",
            "health": "readable",
            "health_written_unix": 45,
            "health_stale": false,
            "sensors": [{
                "id": "exec", "state": "bound", "last_ok_unix": null,
                "readings": 0, "errors": 0, "reason": null,
            }],
            "probes": {"connected": 0, "events": 0, "dropped": 0, "rejected": 0, "decode_errors": 0},
            "findings_state": "readable",
            "findings_complete": false,
            "findings": [],
            "inbox": {
                "owner_epoch": saved.request.ticket.owner_epoch,
                "source_current": true,
                "coverage_gap": false,
                "skipped_unattributed": 0,
                "queued": 0,
                "in_flight": 0,
                "pending_total": 1,
                "as_of_unix": 50,
                "answer_scope": saved.recipient,
                "questions": [{
                    "ticket": saved.request.ticket,
                    "severity": "medium", "sensor": "exec", "uid": null, "cgroup_kid": null,
                    "asked_unix": 40, "expires_unix": 60,
                }],
            },
        }))
    }

    #[tokio::test]
    async fn dod_failed_local_persistence_never_dispatches_an_answer() {
        let attempts = std::cell::Cell::new(0);
        let result = persist_then_dispatch(
            async { Err(DodError::Storage("fixture fsync".into())) },
            async {
                attempts.set(attempts.get() + 1);
                Ok(())
            },
        )
        .await;
        assert!(matches!(result, Err(DodError::Storage(_))));
        assert_eq!(attempts.get(), 0);
        let result = persist_then_dispatch(async { Ok(()) }, async {
            attempts.set(attempts.get() + 1);
            Ok(())
        })
        .await;
        assert_eq!(result, Ok(()));
        assert_eq!(attempts.get(), 1);
    }

    #[test]
    fn dod_answer_requires_the_current_exact_occurrence_and_negotiated_recipient() -> TestResult {
        let saved = recovery()?;
        let mut current = inbox(&saved)?;
        current.validate()?;
        assert!(eligible(&current, &saved, true));
        current.health_stale = None;
        assert!(!eligible(&current, &saved, true));
        current.health_stale = Some(false);
        current.source = wire::ExportSource::Unverified;
        assert!(!eligible(&current, &saved, true));
        current.source = wire::ExportSource::System;
        let page = current.inbox.as_mut().ok_or("missing fixture inbox")?;
        page.answer_scope = Some("99".repeat(32));
        assert!(!recipient_matches(&current, &saved));
        assert!(!eligible(&current, &saved, true));
        let page = current.inbox.as_mut().ok_or("missing fixture inbox")?;
        page.answer_scope = Some(saved.recipient.clone());
        page.questions[0].ticket.revision += 1;
        assert!(!eligible(&current, &saved, true));
        let page = current.inbox.as_mut().ok_or("missing fixture inbox")?;
        page.questions[0].ticket = saved.request.ticket.clone();
        page.questions[0].expires_unix = page.as_of_unix;
        assert!(!eligible(&current, &saved, true));
        let page = current.inbox.as_mut().ok_or("missing fixture inbox")?;
        page.questions[0].expires_unix += 10;
        page.question_gap = true;
        assert!(!eligible(&current, &saved, true));
        Ok(())
    }

    #[test]
    fn dod_reply_after_dispatch_keeps_even_denial_or_revocation_unknown() -> TestResult {
        let saved = recovery()?;
        let source = DodSourceIdentity(harw_types::SessionId::new());
        for (error, peer_revoked) in [
            (DodError::PeerRevoked, true),
            (DodError::Denied, false),
            (DodError::Unavailable, false),
            (DodError::Busy, false),
        ] {
            assert!(matches!(answer_outcome(&source, &saved, Err(error)),
                Err(DodError::OutcomeUnknown { request_id, peer_revoked: observed })
                    if request_id == saved.request_id() && observed == peer_revoked));
        }
        let receipt = wire::AnswerReceipt {
            request: saved.request.clone(),
            accepted_unix: 52,
            disposition: wire::AnswerDisposition::TriageQueued,
        };
        assert_eq!(
            answer_outcome(&source, &saved, Ok(receipt.clone()))?.request_id(),
            saved.request_id()
        );
        let mut wrong = receipt;
        wrong.request.ticket.revision += 1;
        assert!(matches!(
            answer_outcome(&source, &saved, Ok(wrong)),
            Err(DodError::OutcomeUnknown { .. })
        ));
        Ok(())
    }

    #[test]
    fn dod_read_projection_preserves_legacy_unknown_and_scopes_page_cursors() -> TestResult {
        let saved = recovery()?;
        let mut checked = inbox(&saved)?;
        let current = checked.inbox.as_mut().ok_or("missing fixture inbox")?;
        current.question_next = Some(wire::DodQuestionCursor {
            owner_epoch: current.owner_epoch.clone(),
            revision: saved.request.ticket.revision,
        });
        let scoped = DodSourceIdentity(harw_types::SessionId::new());
        let read = DodSnapshot::from_wire(checked, &scoped, None, Some(saved.recipient()), true);
        assert!(read.coverage.is_none());
        assert_eq!(read.sensors[0].readings, None);
        assert_eq!(read.sensors[0].errors, None);
        assert!(
            read.probes
                .is_some_and(|probes| probes.connected.is_none() && probes.events.is_none())
        );
        let page = read.inbox.ok_or("missing inbox projection")?;
        let after = page.next.ok_or("missing cursor")?;
        assert_eq!(after.visit, scoped);
        assert_ne!(after.visit, DodSourceIdentity(harw_types::SessionId::new()));
        assert!(page.questions[0].answer_available());
        assert_eq!(page.questions[0].visit, scoped);
        Ok(())
    }

    #[test]
    fn dod_dedicated_receipt_and_paged_inbox_keep_distinct_recipient_bindings() -> TestResult {
        let mut saved = recovery()?;
        let legacy = saved.metadata();
        assert_eq!(DodRecovery::from_metadata(legacy)?.caller, None);

        let actor = saved.recipient.clone();
        let caller = "21".repeat(32);
        saved.caller = Some(caller.clone());
        let mut snapshot = inbox(&saved)?;
        assert!(eligible(&snapshot, &saved, true));
        assert!(!eligible(&snapshot, &saved, false));

        let page = snapshot.inbox.as_mut().ok_or("missing fixture inbox")?;
        page.answer_scope = None;
        assert!(!eligible(&snapshot, &saved, true));
        assert!(!eligible(&snapshot, &saved, false));
        saved.recipient = caller.clone();
        assert!(eligible(&snapshot, &saved, false));

        let restored = DodRecovery::from_metadata(saved.metadata())?;
        assert_eq!(restored.caller.as_deref(), Some(caller.as_str()));
        assert_eq!(restored.recipient(), caller);
        assert_ne!(restored.recipient(), actor);
        Ok(())
    }
}
