//! Durable, bounded storage for one explicitly admitted sealed-child-info mailbox.
//!
//! The transport owner authenticates and rechecks the pinned sender or recipient
//! before calling this storage layer. A broker acknowledgement proves storage only.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::{
    fd::AsFd,
    unix::fs::{FileExt, MetadataExt},
};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use aws_lc_rs::signature::{ML_DSA_65, ParsedPublicKey};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, open_beneath, open_dir_nofollow, same_file_at,
    write_atomic_at_with_outcome,
};
use harw_node_transport::{
    NodeBody, OwnerProcessChannelBinding, empty_body, full_body, owner_process_channel_binding_of,
};
use harw_onion::OnionPublication;
use harw_protocol::channel::{
    INTERNAL_CHILD_INFO_BROKER_CONTENT_TYPE, INTERNAL_CHILD_INFO_BROKER_DEPOSIT,
    INTERNAL_CHILD_INFO_BROKER_FETCH, INTERNAL_CHILD_INFO_BROKER_PROOF_SOURCE_CONTENT_TYPE,
    INTERNAL_CHILD_INFO_BROKER_RECEIPT, INTERNAL_CHILD_INFO_BROKER_ROUTE_BYTES,
    INTERNAL_CHILD_INFO_BROKER_SETTLE, INTERNAL_CHILD_INFO_RECEIPT_CONTENT_TYPE,
    INTERNAL_SEALED_CHILD_INFO_CONTENT_TYPE,
};
use harw_protocol::e2ee::{
    MAX_SEALED_CONTROL_FRAME_BYTES, SealedControlFrame, SealedControlPlane,
    child_info::CHILD_INFO_MAX_LIFETIME_MS,
    credential::MESSAGE_PUBLIC_KEY_BYTES,
    receipt::{SEALED_CHILD_INFO_RECEIPT_BYTES, SignedChildInfoReceipt},
};
use harw_types::{ContentDigest, NodeId};
use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt as _, Limited};
use hyper::body::Incoming;
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, sleep_until};

use super::grant_deadline::GrantDeadline;
use super::{InternalProbeIntake, PIN_RECHECK, PeerPolicy, Probe};
use crate::ListenerError;

const STATE: &str = "mailbox-v1.bin";
const LOCK: &str = "mailbox.lock";
const INITIALIZED_MARKER: &[u8] = b"1";
const RETIRED_MARKER: &[u8] = b"R";
const MAGIC: &[u8; 4] = b"HWB1";
const NONCE_BYTES: usize = 24;
const MAX_PENDING: usize = 16;
const MAX_ROWS: usize = 64;
pub const MAX_CHILD_INFO_BROKER_ROUTES: usize = 16;
const RETENTION_INTERVAL: Duration = Duration::from_secs(10);
const RECEIPT_GRACE_MS: u64 = 10 * 60 * 1000;
const MAX_SNAPSHOT_BYTES: usize = 4
    * (MAX_PENDING * MAX_SEALED_CONTROL_FRAME_BYTES + MAX_ROWS * SEALED_CHILD_INFO_RECEIPT_BYTES)
    + 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SealedBrokerError {
    #[error("broker route refused")]
    Refused,
    #[error("broker message identity conflict")]
    Conflict,
    #[error("broker route queue full")]
    Capacity,
    #[error("broker storage unavailable")]
    Storage,
    #[error("broker storage update may have committed")]
    Uncertain,
}

use SealedBrokerError as Error;

/// Trusted composition fixes all selectors and signer keys before opening
/// the route. An opaque route selector alone conveys no authority.
pub struct ChildInfoBrokerScope {
    pub route: [u8; 32],
    pub context: [u8; 32],
    pub sender: [u8; 32],
    pub recipient: [u8; 32],
    pub sender_signing_key: [u8; MESSAGE_PUBLIC_KEY_BYTES],
    pub recipient_signing_key: [u8; MESSAGE_PUBLIC_KEY_BYTES],
    pub valid_until_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerDeposit {
    Queued,
    AlreadyRecorded,
}

#[derive(Debug, PartialEq, Eq)]
pub enum BrokerFetch {
    Delivery(Vec<u8>),
    ReceiptOnly(Vec<u8>),
}

pub struct ChildInfoBrokerPeer {
    pub node: NodeId,
    pub key_fingerprint: [u8; 32],
}

/// Independent grants for the sender and recipient on an exact mailbox.
/// The owner supplies a nonblocking current-policy snapshot. A denial is
/// sticky for this mount and causes the mailbox to be retired durably.
pub struct ChildInfoBrokerRoute {
    pub queue: ChildInfoBrokerQueue,
    pub sender: ChildInfoBrokerPeer,
    pub recipient: ChildInfoBrokerPeer,
    pub current: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl ChildInfoBrokerRoute {
    /// Pin the wall deadline to this mount's monotonic clock.
    pub(super) fn observe_deadline(&self) -> GrantDeadline {
        GrantDeadline::observe(self.queue.scope.valid_until_ms)
    }
}

#[derive(Default)]
pub(super) struct Routes {
    entries: HashMap<[u8; INTERNAL_CHILD_INFO_BROKER_ROUTE_BYTES], Arc<MountedRoute>>,
    maintaining: AtomicBool,
    changed: Arc<Notify>,
}

impl Routes {
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn start_retention(self: &Arc<Self>) {
        if self.entries.is_empty() || self.maintaining.swap(true, Ordering::AcqRel) {
            return;
        }
        let routes = Arc::downgrade(self);
        let changed = self.changed.clone();
        tokio::spawn(async move {
            loop {
                let Some(routes) = routes.upgrade() else {
                    break;
                };
                let result = tokio::task::spawn_blocking(move || {
                    for mounted in routes.entries.values() {
                        let observed = mounted.deadline.effective_time();
                        let retired = !mounted.current();
                        // A known withdrawal is durable even with no wall
                        // clock reading. Sweep retains the last stored clock.
                        if let Some(time) = observed.or(retired.then_some(0))
                            && mounted.grant.queue.sweep(time, retired).is_err()
                        {
                            tracing::debug!("sealed broker retention could not update a mailbox");
                        }
                    }
                    routes
                        .entries
                        .values()
                        .filter(|mounted| {
                            !mounted.withdrawn.load(Ordering::Acquire)
                                && !mounted.grant.queue.retired.load(Ordering::Acquire)
                        })
                        .fold(Instant::now() + RETENTION_INTERVAL, |next, mounted| {
                            mounted.deadline.no_later_than(next)
                        })
                })
                .await;
                let next = result.unwrap_or_else(|_| {
                    tracing::debug!("sealed broker retention worker failed");
                    Instant::now() + RETENTION_INTERVAL
                });
                tokio::select! {
                    () = changed.notified() => {},
                    () = sleep_until(next) => {},
                }
            }
        });
    }
}

pub(super) struct MountedRoute {
    grant: ChildInfoBrokerRoute,
    deadline: GrantDeadline,
    peers: Arc<PeerPolicy>,
    withdrawn: AtomicBool,
    changed: Arc<Notify>,
}

impl MountedRoute {
    fn current(&self) -> bool {
        if self.withdrawn.load(Ordering::Acquire)
            || self.grant.queue.retired.load(Ordering::Acquire)
        {
            return false;
        }
        let current = self.deadline.is_live()
            && self
                .peers
                .admits(&self.grant.sender.node, self.grant.sender.key_fingerprint)
            && self.peers.admits(
                &self.grant.recipient.node,
                self.grant.recipient.key_fingerprint,
            )
            && (self.grant.current)();
        if !current && !self.withdrawn.swap(true, Ordering::AcqRel) {
            self.changed.notify_one();
        }
        !self.withdrawn.load(Ordering::Acquire)
    }

    async fn retired(&self) {
        while self.current() {
            self.deadline.until_next_check(PIN_RECHECK).await;
        }
    }
}

pub(super) fn routes(
    intake: &InternalProbeIntake,
    bindings: impl IntoIterator<Item = ChildInfoBrokerRoute>,
) -> Result<Routes, ListenerError> {
    let mut routes = HashMap::new();
    let changed = Arc::new(Notify::new());
    for binding in bindings {
        if routes.len() >= MAX_CHILD_INFO_BROKER_ROUTES
            || binding.sender.node == binding.recipient.node
            || binding.sender.key_fingerprint == binding.recipient.key_fingerprint
            || !intake.admits_peer_pin(&binding.sender.node, binding.sender.key_fingerprint)
            || !intake.admits_peer_pin(&binding.recipient.node, binding.recipient.key_fingerprint)
            || !(binding.current)()
        {
            return Err(ListenerError::UnknownPeer);
        }
        let route = binding.queue.route();
        let deadline = binding.observe_deadline();
        if !deadline.is_live() || binding.queue.retired.load(Ordering::Acquire) {
            return Err(ListenerError::UnknownPeer);
        }
        let mounted = MountedRoute {
            deadline,
            grant: binding,
            peers: Arc::clone(&intake.peers),
            withdrawn: AtomicBool::new(false),
            changed: changed.clone(),
        };
        if routes.insert(route, Arc::new(mounted)).is_some() {
            return Err(ListenerError::UnknownPeer);
        }
    }
    Ok(Routes {
        entries: routes,
        maintaining: AtomicBool::new(false),
        changed,
    })
}

#[derive(Clone)]
pub(super) struct Connection {
    routes: Arc<Routes>,
    readiness: Arc<OnceLock<OwnerProcessChannelBinding>>,
    used: Arc<AtomicBool>,
}

impl Connection {
    pub(super) fn new(routes: Arc<Routes>) -> Self {
        Self {
            routes,
            readiness: Arc::default(),
            used: Arc::default(),
        }
    }

    pub(super) fn record_probe(&self, service: &Probe, request: &Request<Incoming>) {
        if let Some(peer) = BrokerAdmission::authenticate(service, request)
            && self.routes.entries.values().any(|binding| {
                binding.grant.sender.node == *peer.node_id()
                    || binding.grant.recipient.node == *peer.node_id()
            })
        {
            let _ = self.readiness.set(peer.channel);
        }
    }
}

/// A fixed enrolled peer on this exact publication and authenticated
/// connection. Per-mailbox role and policy checks are separate.
#[derive(Clone)]
struct BrokerAdmission {
    publication: OnionPublication,
    draining: watch::Receiver<bool>,
    channel: OwnerProcessChannelBinding,
    peers: Arc<PeerPolicy>,
    key: [u8; 32],
}

impl BrokerAdmission {
    fn authenticate(service: &Probe, request: &Request<Incoming>) -> Option<Self> {
        if !service.admitted(request) {
            return None;
        }
        let channel = owner_process_channel_binding_of(request)?;
        let key = channel.verified_peer_key_fingerprint()?;
        let admission = Self {
            publication: service.publication.clone(),
            draining: service.draining.clone(),
            channel,
            peers: service.peers.clone(),
            key,
        };
        admission.is_live().then_some(admission)
    }

    fn node_id(&self) -> &NodeId {
        &self.channel.peer().node_id
    }

    fn key_fingerprint(&self) -> [u8; 32] {
        self.key
    }

    fn is_live(&self) -> bool {
        !*self.draining.borrow()
            && self.publication.is_live()
            && self.channel.is_live()
            && self.peers.admits(self.node_id(), self.key)
    }

    async fn retired(&self) {
        let mut draining = self.draining.clone();
        let drained = async move {
            let _ = draining.wait_for(|requested| *requested).await;
        };
        let peer_retired = async {
            while self.is_live() {
                tokio::time::sleep(PIN_RECHECK).await;
            }
        };
        tokio::select! {
            biased;
            () = drained => {}
            () = self.publication.retired() => {}
            () = peer_retired => {}
        }
    }
}

fn child_info_reply(status: StatusCode) -> Response<NodeBody> {
    let mut response = Response::new(empty_body());
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Deposit,
    Fetch,
    Settle,
    Receipt,
}

struct PreparedReply {
    response: Response<NodeBody>,
    live_window: Option<(u64, u64)>,
}

impl PreparedReply {
    fn empty(status: StatusCode) -> Self {
        Self {
            response: child_info_reply(status),
            live_window: None,
        }
    }

    fn publish(self, now: Option<u64>, mailbox_deadline: u64) -> Response<NodeBody> {
        if !now.is_some_and(|now| {
            now < mailbox_deadline
                && self
                    .live_window
                    .is_none_or(|(start, end)| (start..end).contains(&now))
        }) {
            return child_info_reply(StatusCode::SERVICE_UNAVAILABLE);
        }
        self.response
    }
}

impl Operation {
    pub(super) fn from_path(path: &str) -> Option<Self> {
        match path {
            INTERNAL_CHILD_INFO_BROKER_DEPOSIT => Some(Self::Deposit),
            INTERNAL_CHILD_INFO_BROKER_FETCH => Some(Self::Fetch),
            INTERNAL_CHILD_INFO_BROKER_SETTLE => Some(Self::Settle),
            INTERNAL_CHILD_INFO_BROKER_RECEIPT => Some(Self::Receipt),
            _ => None,
        }
    }

    fn body_limit(self) -> usize {
        INTERNAL_CHILD_INFO_BROKER_ROUTE_BYTES
            + match self {
                Self::Deposit => MAX_SEALED_CONTROL_FRAME_BYTES,
                Self::Fetch => 0,
                Self::Settle => SEALED_CHILD_INFO_RECEIPT_BYTES,
                Self::Receipt => 32,
            }
    }

    pub(super) async fn serve(
        self,
        connection: &Connection,
        service: &Probe,
        request: Request<Incoming>,
    ) -> Response<NodeBody> {
        if request.uri().query().is_some() {
            return child_info_reply(StatusCode::NOT_FOUND);
        }
        let Some(admission) = BrokerAdmission::authenticate(service, &request) else {
            return child_info_reply(StatusCode::FORBIDDEN);
        };
        if request.method() != Method::POST {
            return child_info_reply(StatusCode::METHOD_NOT_ALLOWED);
        }
        let headers = request.headers();
        if headers.get(header::CONTENT_TYPE)
            != Some(&HeaderValue::from_static(
                INTERNAL_CHILD_INFO_BROKER_CONTENT_TYPE,
            ))
            || headers.contains_key(header::CONTENT_ENCODING)
            || headers.contains_key(header::UPGRADE)
        {
            return child_info_reply(StatusCode::BAD_REQUEST);
        }
        if !connection
            .readiness
            .get()
            .is_some_and(|channel| channel.same_live_channel(&admission.channel))
            || connection.used.swap(true, Ordering::AcqRel)
        {
            return child_info_reply(StatusCode::FORBIDDEN);
        }
        let read = tokio::select! {
            biased;
            _ = admission.retired() => return child_info_reply(StatusCode::FORBIDDEN),
            result = Limited::new(request.into_body(), self.body_limit()).collect() => result,
        };
        let Ok(read) = read else {
            return child_info_reply(StatusCode::BAD_REQUEST);
        };
        if read.trailers().is_some() {
            return child_info_reply(StatusCode::BAD_REQUEST);
        }
        let body = read.to_bytes();
        let Some((route, argument)) =
            body.split_first_chunk::<INTERNAL_CHILD_INFO_BROKER_ROUTE_BYTES>()
        else {
            return child_info_reply(StatusCode::BAD_REQUEST);
        };
        if match self {
            Self::Deposit => argument.is_empty(),
            Self::Fetch => !argument.is_empty(),
            Self::Settle => argument.len() != SEALED_CHILD_INFO_RECEIPT_BYTES,
            Self::Receipt => argument.len() != 32,
        } {
            return child_info_reply(StatusCode::BAD_REQUEST);
        }
        let Some(binding) = connection.routes.entries.get(route).cloned() else {
            return child_info_reply(StatusCode::FORBIDDEN);
        };
        if !self.admits(&binding, &admission) {
            return child_info_reply(StatusCode::FORBIDDEN);
        }
        let peer = admission.clone();
        let worker_binding = Arc::clone(&binding);
        // The disk operation can outlive a dropped HTTP request. Its permit
        // lasts only until that request finishes, independent of the socket.
        let (_request, request_live) = watch::channel(());
        let apply = tokio::task::spawn_blocking(move || {
            self.apply(
                &worker_binding,
                &peer,
                &body[INTERNAL_CHILD_INFO_BROKER_ROUTE_BYTES..],
                &request_live,
            )
        });
        tokio::select! {
            biased;
            _ = admission.retired() => child_info_reply(StatusCode::SERVICE_UNAVAILABLE),
            () = binding.retired() => child_info_reply(StatusCode::SERVICE_UNAVAILABLE),
            result = apply => match result {
                Ok(Ok(reply)) if self.admits(&binding, &admission) => {
                    reply.publish(binding.deadline.effective_time(), binding.grant.queue.scope.valid_until_ms)
                }
                Ok(Err(Error::Refused)) => child_info_reply(StatusCode::FORBIDDEN),
                Ok(Err(Error::Conflict)) => child_info_reply(StatusCode::CONFLICT),
                Ok(Err(Error::Capacity)) => child_info_reply(StatusCode::TOO_MANY_REQUESTS),
                _ => child_info_reply(StatusCode::SERVICE_UNAVAILABLE),
            }
        }
    }

    fn admits(self, binding: &MountedRoute, peer: &BrokerAdmission) -> bool {
        let required = match self {
            Self::Deposit | Self::Receipt => &binding.grant.sender,
            Self::Fetch | Self::Settle => &binding.grant.recipient,
        };
        peer.node_id() == &required.node
            && peer.key_fingerprint() == required.key_fingerprint
            && peer.is_live()
            && binding.current()
    }

    fn apply(
        self,
        binding: &MountedRoute,
        peer: &BrokerAdmission,
        bytes: &[u8],
        request_live: &watch::Receiver<()>,
    ) -> Result<PreparedReply, Error> {
        let queue = &binding.grant.queue;
        let time = binding.deadline.effective_time().ok_or(Error::Storage)?;
        let admitted = || request_live.has_changed().is_ok() && self.admits(binding, peer);
        let (body, content_type, live_window) = match self {
            Self::Deposit => {
                queue.deposit(bytes, time, admitted)?;
                return Ok(PreparedReply::empty(StatusCode::ACCEPTED));
            }
            Self::Settle => {
                queue.settle(bytes, time, admitted)?;
                return Ok(PreparedReply::empty(StatusCode::NO_CONTENT));
            }
            Self::Fetch => match queue.fetch(time, admitted)? {
                Some(BrokerFetch::Delivery(body)) => {
                    let expiry = frame_expiry(&body)?;
                    (
                        Some(body),
                        INTERNAL_SEALED_CHILD_INFO_CONTENT_TYPE,
                        Some((time, expiry)),
                    )
                }
                Some(BrokerFetch::ReceiptOnly(body)) => {
                    let expiry = frame_expiry(&body)?;
                    (
                        Some(body),
                        INTERNAL_CHILD_INFO_BROKER_PROOF_SOURCE_CONTENT_TYPE,
                        Some((time, expiry.saturating_add(RECEIPT_GRACE_MS))),
                    )
                }
                None => return Ok(PreparedReply::empty(StatusCode::NO_CONTENT)),
            },
            Self::Receipt => (
                queue.receipt(
                    bytes.try_into().map_err(|_| Error::Refused)?,
                    time,
                    admitted,
                )?,
                INTERNAL_CHILD_INFO_RECEIPT_CONTENT_TYPE,
                None,
            ),
        };
        let Some(body) = body else {
            return Ok(PreparedReply::empty(StatusCode::NO_CONTENT));
        };
        let mut response = child_info_reply(StatusCode::OK);
        *response.body_mut() = full_body(body);
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
        Ok(PreparedReply {
            response,
            live_window,
        })
    }
}

fn frame_expiry(wire: &[u8]) -> Result<u64, Error> {
    SealedControlFrame::decode(wire)
        .map(|frame| frame.header().expires_at_ms)
        .map_err(|_| Error::Storage)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Slot {
    digest: [u8; 32],
    message_id: [u8; 16],
    sequence: u64,
    issued_at_ms: u64,
    expires_at_ms: u64,
    #[serde(default)]
    offered: bool,
    ciphertext: Option<Vec<u8>>,
    receipt: Option<Vec<u8>>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    observed_at_ms: u64,
    slots: Vec<Slot>,
    #[serde(default)]
    retired: bool,
}

impl Snapshot {
    fn prune(&mut self, now_ms: u64) -> bool {
        let prior = self.observed_at_ms;
        let mut changed = false;
        self.slots.retain_mut(|row| {
            if now_ms >= row.expires_at_ms.saturating_add(RECEIPT_GRACE_MS) {
                changed = true;
                return false;
            }
            if now_ms >= row.expires_at_ms {
                if row.offered {
                    changed |= row.ciphertext.is_some() && prior < row.expires_at_ms;
                } else {
                    changed |= row.ciphertext.take().is_some();
                }
            }
            true
        });
        changed
    }
}

#[derive(Clone, Copy)]
enum OpenMailbox {
    Existing,
    New,
    Configured,
}

/// Holds exclusive ownership of an already private directory. All durable
/// metadata and ciphertext are authenticated under a separate local key.
/// Only trusted route adapters can call the mailbox after peer admission.
pub struct ChildInfoBrokerQueue {
    scope: ChildInfoBrokerScope,
    sender: ParsedPublicKey,
    recipient: ParsedPublicKey,
    storage_key: XChaCha20Poly1305,
    aad: Vec<u8>,
    dir: File,
    writer: Mutex<File>,
    retired: AtomicBool,
}

impl ChildInfoBrokerQueue {
    /// Create an empty mailbox in a private directory reserved by the owner.
    pub fn provision(
        root: &Path,
        scope: ChildInfoBrokerScope,
        key: &[u8; 32],
    ) -> Result<Self, Error> {
        Self::mount(root, scope, key, OpenMailbox::New)
    }

    /// Reopen existing state. A missing or unreadable snapshot refuses the
    /// route. Restart does not create an empty replacement mailbox.
    pub fn open(root: &Path, scope: ChildInfoBrokerScope, key: &[u8; 32]) -> Result<Self, Error> {
        Self::mount(root, scope, key, OpenMailbox::Existing)
    }

    /// Activate a trusted configuration. An interrupted first initialization
    /// is resumable. A missing snapshot after initialization fails closed.
    pub fn open_or_provision(
        root: &Path,
        scope: ChildInfoBrokerScope,
        key: &[u8; 32],
    ) -> Result<Self, Error> {
        Self::mount(root, scope, key, OpenMailbox::Configured)
    }

    fn mount(
        root: &Path,
        scope: ChildInfoBrokerScope,
        key: &[u8; 32],
        mode: OpenMailbox,
    ) -> Result<Self, Error> {
        if !root.is_absolute()
            || [
                scope.route,
                scope.context,
                scope.sender,
                scope.recipient,
                *key,
            ]
            .contains(&[0; 32])
            || scope.sender == scope.recipient
            || scope.sender_signing_key == scope.recipient_signing_key
            || scope.valid_until_ms == 0
        {
            return Err(Error::Refused);
        }
        let sender = ParsedPublicKey::new(&ML_DSA_65, &scope.sender_signing_key)
            .map_err(|_| Error::Refused)?;
        let recipient = ParsedPublicKey::new(&ML_DSA_65, &scope.recipient_signing_key)
            .map_err(|_| Error::Refused)?;
        let mut aad = b"harw:sealed-child-info:private-broker-mailbox:v1\0".to_vec();
        for value in [scope.route, scope.context, scope.sender, scope.recipient] {
            aad.extend_from_slice(&value);
        }
        aad.extend_from_slice(ContentDigest::of(&scope.sender_signing_key).as_bytes());
        aad.extend_from_slice(ContentDigest::of(&scope.recipient_signing_key).as_bytes());
        aad.extend_from_slice(&scope.valid_until_ms.to_be_bytes());
        let storage_key = XChaCha20Poly1305::new_from_slice(key).map_err(|_| Error::Refused)?;
        let dir = File::from(open_dir_nofollow(root).map_err(|_| Error::Storage)?);
        ensure_owned_directory(&dir).map_err(|_| Error::Storage)?;
        if dir.metadata().map_err(|_| Error::Storage)?.mode() & 0o077 != 0 {
            return Err(Error::Storage);
        }
        let open_mode = match mode {
            OpenMailbox::New => OpenMode {
                read: true,
                ..OpenMode::write_create_new(0o600)
            },
            OpenMailbox::Existing => OpenMode::read_write(),
            OpenMailbox::Configured => OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        };
        let lock =
            open_beneath(dir.as_fd(), Path::new(LOCK), open_mode).map_err(|_| Error::Storage)?;
        Self::private_file(&lock)?;
        lock.try_lock().map_err(|_| Error::Conflict)?;
        let queue = Self {
            scope,
            sender,
            recipient,
            storage_key,
            aad,
            dir,
            writer: Mutex::new(lock),
            retired: AtomicBool::new(false),
        };
        queue.initialize(mode)?;
        Ok(queue)
    }

    fn initialize(&self, mode: OpenMailbox) -> Result<(), Error> {
        let writer = self.lock_writer()?;
        let marker_len = writer.metadata().map_err(|_| Error::Storage)?.len();
        let initialized = marker_len != 0;
        let retired = marker_len > INITIALIZED_MARKER.len() as u64;
        match open_beneath(self.dir.as_fd(), Path::new(STATE), OpenMode::read_only()) {
            Ok(_) if matches!(mode, OpenMailbox::New) => return Err(Error::Conflict),
            Ok(_) => {
                let state = self.load()?;
                self.retired
                    .store(retired || state.retired, Ordering::Release);
            }
            Err(error)
                if error.kind() == ErrorKind::NotFound
                    && !initialized
                    && !matches!(mode, OpenMailbox::Existing) =>
            {
                self.store(&Snapshot::default())?;
            }
            Err(_) => return Err(Error::Storage),
        }
        // Make the state durable before the lock gains its initialization
        // marker. Once the marker exists a missing spool is never recreated.
        self.dir.sync_all().map_err(|_| Error::Uncertain)?;
        if !initialized {
            (&*writer)
                .write_all(INITIALIZED_MARKER)
                .map_err(|_| Error::Uncertain)?;
            writer.sync_all().map_err(|_| Error::Uncertain)?;
        }
        Ok(())
    }

    fn private_file(file: &File) -> Result<(), Error> {
        ensure_private_regular(file).map_err(|_| Error::Storage)?;
        if file.metadata().map_err(|_| Error::Storage)?.nlink() != 1 {
            return Err(Error::Storage);
        }
        Ok(())
    }

    fn lock_writer(&self) -> Result<MutexGuard<'_, File>, Error> {
        let writer = self.writer.lock().map_err(|_| Error::Storage)?;
        if !same_file_at(self.dir.as_fd(), Path::new(LOCK), &writer).map_err(|_| Error::Storage)? {
            return Err(Error::Storage);
        }
        Ok(writer)
    }

    pub(super) fn sweep(&self, now_ms: u64, revoked: bool) -> Result<(), Error> {
        let writer = self.lock_writer()?;
        let mut state = self.load()?;
        if revoked
            || self.retired.load(Ordering::Acquire)
            || state.retired
            || now_ms >= self.scope.valid_until_ms
        {
            // Keep the withdrawal fence separately from the replaceable spool.
            if writer.metadata().map_err(|_| Error::Storage)?.len()
                <= INITIALIZED_MARKER.len() as u64
            {
                writer
                    .write_all_at(RETIRED_MARKER, INITIALIZED_MARKER.len() as u64)
                    .map_err(|_| Error::Uncertain)?;
            }
            writer.sync_all().map_err(|_| Error::Uncertain)?;
            self.retired.store(true, Ordering::Release);
            if state.retired && state.slots.is_empty() {
                return self.dir.sync_all().map_err(|_| Error::Uncertain);
            }
            state.retired = true;
            state.slots.clear();
            state.observed_at_ms = state.observed_at_ms.max(now_ms);
            return self.store(&state);
        }
        if now_ms >= state.observed_at_ms && state.prune(now_ms) {
            state.observed_at_ms = now_ms;
            self.store(&state)?;
        } else {
            self.dir.sync_all().map_err(|_| Error::Uncertain)?;
        }
        Ok(())
    }

    fn load(&self) -> Result<Snapshot, Error> {
        let mut file = open_beneath(self.dir.as_fd(), Path::new(STATE), OpenMode::read_only())
            .map_err(|_| Error::Storage)?;
        Self::private_file(&file)?;
        let mut wire = Vec::new();
        (&mut file)
            .take(MAX_SNAPSHOT_BYTES as u64 + 1)
            .read_to_end(&mut wire)
            .map_err(|_| Error::Storage)?;
        if wire.len() > MAX_SNAPSHOT_BYTES
            || !wire.starts_with(MAGIC)
            || !same_file_at(self.dir.as_fd(), Path::new(STATE), &file)
                .map_err(|_| Error::Storage)?
        {
            return Err(Error::Storage);
        }
        let nonce: [u8; NONCE_BYTES] = wire
            .get(4..4 + NONCE_BYTES)
            .ok_or(Error::Storage)?
            .try_into()
            .map_err(|_| Error::Storage)?;
        let bytes = self
            .storage_key
            .decrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: &wire[4 + NONCE_BYTES..],
                    aad: &self.aad,
                },
            )
            .map_err(|_| Error::Storage)?;
        let state: Snapshot = serde_json::from_slice(&bytes).map_err(|_| Error::Storage)?;
        if state.slots.len() > MAX_ROWS
            || state
                .slots
                .iter()
                .filter(|row| row.ciphertext.is_some())
                .count()
                > MAX_PENDING
        {
            return Err(Error::Storage);
        }
        Ok(state)
    }

    fn store(&self, state: &Snapshot) -> Result<(), Error> {
        let bytes = serde_json::to_vec(state).map_err(|_| Error::Storage)?;
        let mut nonce = [0; NONCE_BYTES];
        getrandom::fill(&mut nonce).map_err(|_| Error::Storage)?;
        let encrypted = self
            .storage_key
            .encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: &bytes,
                    aad: &self.aad,
                },
            )
            .map_err(|_| Error::Storage)?;
        let mut wire = MAGIC.to_vec();
        wire.extend_from_slice(&nonce);
        wire.extend_from_slice(&encrypted);
        if wire.len() > MAX_SNAPSHOT_BYTES {
            return Err(Error::Capacity);
        }
        match write_atomic_at_with_outcome(
            self.dir.as_fd(),
            OsStr::new(STATE),
            &wire,
            AtomicWriteOptions::private(),
        )
        .map_err(|_| Error::Storage)?
        {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(Error::Uncertain),
        }
    }

    fn transaction<T>(
        &self,
        now_ms: u64,
        admits: impl Fn() -> bool,
        change: impl FnOnce(&mut Snapshot) -> Result<(T, bool), Error>,
    ) -> Result<T, Error> {
        let _writer = self.lock_writer()?;
        if self.retired.load(Ordering::Acquire)
            || !admits()
            || now_ms == 0
            || now_ms >= self.scope.valid_until_ms
        {
            return Err(Error::Refused);
        }
        let mut state = self.load()?;
        if state.retired || now_ms < state.observed_at_ms {
            return Err(Error::Refused);
        }
        // Expiry is a durable retention decision, even if the operation
        // below is refused. Otherwise a backward clock adjustment could
        // make the same expired ciphertext eligible for delivery again.
        let pruned = state.prune(now_ms);
        if pruned {
            state.observed_at_ms = now_ms;
            self.store(&state)?;
        }
        let (output, changed) = change(&mut state)?;
        if !admits() {
            return Err(Error::Refused);
        }
        if changed {
            state.observed_at_ms = now_ms;
            self.store(&state)?;
        } else if !pruned {
            // An exact retry may observe a rename whose directory sync failed.
            self.dir.sync_all().map_err(|_| Error::Uncertain)?;
        }
        if !admits() {
            return Err(Error::Uncertain);
        }
        Ok(output)
    }

    #[must_use]
    pub fn route(&self) -> [u8; 32] {
        self.scope.route
    }

    /// Admit only the original signed frame. A deposit acknowledgement is
    /// evidence of broker storage alone.
    pub fn deposit(
        &self,
        wire: &[u8],
        now_ms: u64,
        admits_sender: impl Fn() -> bool,
    ) -> Result<BrokerDeposit, Error> {
        let frame = SealedControlFrame::decode(wire).map_err(|_| Error::Refused)?;
        let header = frame.header();
        if header.plane != SealedControlPlane::AgentInternal
            || header.context_commitment != self.scope.context
            || header.sender_credential != self.scope.sender
            || header.recipient_credential != self.scope.recipient
            || header.expires_at_ms.saturating_sub(header.issued_at_ms) > CHILD_INFO_MAX_LIFETIME_MS
            || header.expires_at_ms > self.scope.valid_until_ms
            || !(header.issued_at_ms..header.expires_at_ms).contains(&now_ms)
        {
            return Err(Error::Refused);
        }
        self.transaction(now_ms, admits_sender, |state| {
            self.sender
                .verify_sig(&frame.signature_transcript(), frame.signature())
                .map_err(|_| Error::Refused)?;
            let digest = *ContentDigest::of(wire).as_bytes();
            if let Some(existing) = state
                .slots
                .iter()
                .find(|row| row.message_id == header.message_id || row.sequence == header.sequence)
            {
                return if existing.digest == digest {
                    Ok((BrokerDeposit::AlreadyRecorded, false))
                } else {
                    Err(Error::Conflict)
                };
            }
            if state.slots.len() == MAX_ROWS
                || state
                    .slots
                    .iter()
                    .filter(|row| row.ciphertext.is_some())
                    .count()
                    == MAX_PENDING
            {
                return Err(Error::Capacity);
            }
            state.slots.push(Slot {
                digest,
                message_id: header.message_id,
                sequence: header.sequence,
                issued_at_ms: header.issued_at_ms,
                expires_at_ms: header.expires_at_ms,
                offered: false,
                ciphertext: Some(wire.to_vec()),
                receipt: None,
            });
            Ok((BrokerDeposit::Queued, true))
        })
    }

    /// Fetching is repeatable and retains the original byte sequence.
    pub fn fetch(
        &self,
        now_ms: u64,
        admits_recipient: impl Fn() -> bool,
    ) -> Result<Option<BrokerFetch>, Error> {
        self.transaction(now_ms, admits_recipient, |state| {
            let Some(next) = state
                .slots
                .iter_mut()
                .filter(|row| row.ciphertext.is_some())
                .min_by_key(|row| (now_ms >= row.expires_at_ms, row.sequence))
            else {
                return Ok((None, false));
            };
            let wire = next.ciphertext.clone().ok_or(Error::Storage)?;
            if now_ms >= next.expires_at_ms {
                // A previously offered frame can still identify a terminal
                // proof. Persist the observed expiry before exposing it.
                return Ok((
                    Some(BrokerFetch::ReceiptOnly(wire)),
                    state.observed_at_ms < next.expires_at_ms,
                ));
            }
            let newly_offered = !next.offered;
            next.offered = true;
            Ok((Some(BrokerFetch::Delivery(wire)), newly_offered))
        })
    }

    /// Only a matching terminal receipt signed by the pinned recipient
    /// retires the ciphertext. The broker never produces a domain receipt.
    pub fn settle(
        &self,
        wire: &[u8],
        now_ms: u64,
        admits_recipient: impl Fn() -> bool,
    ) -> Result<(), Error> {
        let signed = SignedChildInfoReceipt::decode(wire).map_err(|_| Error::Refused)?;
        let receipt = signed.receipt;
        if receipt.context != self.scope.context || receipt.recipient != self.scope.recipient {
            return Err(Error::Refused);
        }
        self.transaction(now_ms, admits_recipient, |state| {
            let row = state
                .slots
                .iter_mut()
                .find(|row| {
                    row.digest == receipt.ciphertext
                        && row.sequence == receipt.sequence
                        && row.message_id == receipt.message_id
                })
                .ok_or(Error::Refused)?;
            if !row.offered || !(row.issued_at_ms..=now_ms).contains(&receipt.completed_at_ms) {
                return Err(Error::Refused);
            }
            self.recipient
                .verify_sig(
                    &receipt.signature_transcript().map_err(|_| Error::Refused)?,
                    signed.signature,
                )
                .map_err(|_| Error::Refused)?;
            if let Some(previous) = &row.receipt {
                let previous =
                    SignedChildInfoReceipt::decode(previous).map_err(|_| Error::Storage)?;
                return if previous.receipt.outcome == receipt.outcome {
                    Ok(((), false))
                } else {
                    Err(Error::Conflict)
                };
            }
            row.ciphertext = None;
            row.receipt = Some(wire.to_vec());
            Ok(((), true))
        })
    }

    pub fn receipt(
        &self,
        digest: [u8; 32],
        now_ms: u64,
        admits_sender: impl Fn() -> bool,
    ) -> Result<Option<Vec<u8>>, Error> {
        self.transaction(now_ms, admits_sender, |state| {
            let receipt = state
                .slots
                .iter()
                .find(|row| row.digest == digest && (row.offered || now_ms < row.expires_at_ms))
                .and_then(|row| row.receipt.clone());
            Ok((receipt, false))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
    use harw_protocol::e2ee::{
        SEALED_CONTROL_SIGNATURE_BYTES, SealedControlHeader,
        receipt::{ChildInfoReceipt, SealedChildInfoOutcome},
        sealed_control_signature_transcript,
    };

    use super::*;

    fn broker_scope(
        sender: &PqdsaKeyPair,
        recipient: &PqdsaKeyPair,
        valid_until_ms: u64,
    ) -> Result<ChildInfoBrokerScope, std::array::TryFromSliceError> {
        Ok(ChildInfoBrokerScope {
            route: [3; 32],
            context: [4; 32],
            sender: [5; 32],
            recipient: [6; 32],
            sender_signing_key: sender.public_key().as_ref().try_into()?,
            recipient_signing_key: recipient.public_key().as_ref().try_into()?,
            valid_until_ms,
        })
    }

    fn signed_frame(
        sender: &PqdsaKeyPair,
        header: &SealedControlHeader,
        ciphertext: &[u8],
    ) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let transcript =
            sealed_control_signature_transcript(header, ciphertext).map_err(|_| Error::Refused)?;
        let mut signature = [0; SEALED_CONTROL_SIGNATURE_BYTES];
        assert_eq!(sender.sign(&transcript, &mut signature)?, signature.len());
        Ok(SealedControlFrame::encode(header, ciphertext, &signature)
            .map_err(|_| Error::Refused)?)
    }

    #[test]
    fn broker_bounds_signed_child_info_lifetime_across_retries_and_receipt_grace()
    -> Result<(), Box<dyn std::error::Error>> {
        let sender = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[1; 32])?;
        let recipient = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[2; 32])?;
        let issued = 100;
        let expiry = issued + 600_000;
        let cleanup = expiry + RECEIPT_GRACE_MS;
        let scope = || broker_scope(&sender, &recipient, cleanup + 1);
        let dir = tempfile::tempdir()?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        let key = [7; 32];
        let mailbox = ChildInfoBrokerQueue::provision(dir.path(), scope()?, &key)?;
        let ciphertext = b"opaque broker payload";
        let mut header = SealedControlHeader {
            plane: SealedControlPlane::AgentInternal,
            context_commitment: [4; 32],
            sender_credential: [5; 32],
            recipient_credential: [6; 32],
            message_id: [8; 16],
            sequence: 0,
            issued_at_ms: issued,
            expires_at_ms: expiry + 1,
            envelope_len: u32::try_from(ciphertext.len())?,
        };
        // Less than ten minutes remain on arrival. The signed lifetime still exceeds the cap.
        let over = signed_frame(&sender, &header, ciphertext)?;
        assert_eq!(
            mailbox.deposit(&over, issued + 2, || true),
            Err(Error::Refused)
        );
        assert!(mailbox.load()?.slots.is_empty());

        header.expires_at_ms = expiry;
        let frame = signed_frame(&sender, &header, ciphertext)?;
        assert_eq!(
            mailbox.deposit(&frame, issued + 2, || true)?,
            BrokerDeposit::Queued
        );
        drop(mailbox);
        let mailbox = ChildInfoBrokerQueue::open(dir.path(), scope()?, &key)?;
        header.expires_at_ms = expiry - 1;
        let changed = signed_frame(&sender, &header, ciphertext)?;
        assert_eq!(
            mailbox.deposit(&changed, expiry - 2, || true),
            Err(Error::Conflict)
        );
        assert_eq!(
            mailbox.deposit(&over, expiry - 1, || true),
            Err(Error::Refused)
        );
        assert_eq!(
            mailbox.deposit(&frame, expiry - 1, || true)?,
            BrokerDeposit::AlreadyRecorded
        );
        assert_eq!(mailbox.load()?.slots.len(), 1);
        assert_eq!(
            mailbox.fetch(expiry - 1, || true)?,
            Some(BrokerFetch::Delivery(frame.clone()))
        );
        assert_eq!(
            mailbox.deposit(&frame, expiry, || true),
            Err(Error::Refused)
        );
        for time in [expiry, cleanup - 1] {
            assert_eq!(
                mailbox.fetch(time, || true)?,
                Some(BrokerFetch::ReceiptOnly(frame.clone()))
            );
        }
        assert!(mailbox.fetch(cleanup, || true)?.is_none());
        assert!(mailbox.load()?.slots.is_empty());
        // Pruning records a durable time floor, so clock rollback cannot reopen the slot.
        drop(mailbox);
        let mailbox = ChildInfoBrokerQueue::open(dir.path(), scope()?, &key)?;
        assert_eq!(
            mailbox.deposit(&frame, expiry - 1, || true),
            Err(Error::Refused)
        );

        // A shorter route grant still wins over an otherwise valid lifetime.
        header.issued_at_ms = cleanup;
        header.expires_at_ms = cleanup + 2;
        let beyond_grant = signed_frame(&sender, &header, ciphertext)?;
        assert_eq!(
            mailbox.deposit(&beyond_grant, cleanup, || true),
            Err(Error::Refused)
        );
        Ok(())
    }

    #[test]
    fn broker_reopens_exact_ciphertext_and_only_the_recipient_can_settle_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let sender = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[1; 32])?;
        let recipient = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[2; 32])?;
        let scope = || broker_scope(&sender, &recipient, 10_000);
        let dir = tempfile::tempdir()?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        let key = [7; 32];
        // A crash during first activation can leave this empty lock ahead of
        // its snapshot. The configured opener finishes initialization.
        let lock = dir.path().join(LOCK);
        File::create(&lock)?;
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600))?;
        let mailbox = ChildInfoBrokerQueue::open_or_provision(dir.path(), scope()?, &key)?;
        assert_eq!(std::fs::read(&lock)?.as_slice(), INITIALIZED_MARKER);
        let ciphertext = b"immutable original encrypted envelope";
        let header = SealedControlHeader {
            plane: SealedControlPlane::AgentInternal,
            context_commitment: [4; 32],
            sender_credential: [5; 32],
            recipient_credential: [6; 32],
            message_id: [8; 16],
            sequence: 0,
            issued_at_ms: 10,
            expires_at_ms: 100,
            envelope_len: u32::try_from(ciphertext.len())?,
        };
        let frame = signed_frame(&sender, &header, ciphertext)?;
        let digest = *ContentDigest::of(&frame).as_bytes();
        assert_eq!(mailbox.deposit(&frame, 20, || false), Err(Error::Refused));
        assert_eq!(mailbox.deposit(&frame, 20, || true)?, BrokerDeposit::Queued);
        assert_eq!(
            mailbox.deposit(&frame, 21, || true)?,
            BrokerDeposit::AlreadyRecorded
        );
        assert!(mailbox.receipt(digest, 21, || true)?.is_none());
        let stored = std::fs::read(dir.path().join(STATE))?;
        assert!(
            !stored
                .windows(ciphertext.len())
                .any(|bytes| bytes == ciphertext)
        );
        drop(mailbox);

        assert!(ChildInfoBrokerQueue::open(dir.path(), scope()?, &[8; 32]).is_err());
        let mailbox = ChildInfoBrokerQueue::open(dir.path(), scope()?, &key)?;
        let mut signature = [0; SEALED_CONTROL_SIGNATURE_BYTES];
        let early_receipt =
            ChildInfoReceipt::from_frame(&frame, SealedChildInfoOutcome::Consumed, 21)
                .map_err(|_| Error::Refused)?;
        recipient.sign(
            &early_receipt
                .signature_transcript()
                .map_err(|_| Error::Refused)?,
            &mut signature,
        )?;
        let early_receipt = SignedChildInfoReceipt::encode(early_receipt, &signature)
            .map_err(|_| Error::Refused)?;
        assert_eq!(
            mailbox.settle(&early_receipt, 21, || true),
            Err(Error::Refused)
        );
        assert!(mailbox.receipt(digest, 21, || true)?.is_none());
        assert_eq!(mailbox.fetch(21, || false), Err(Error::Refused));
        assert_eq!(
            mailbox.fetch(21, || true)?,
            Some(BrokerFetch::Delivery(frame.clone()))
        );
        assert_eq!(
            mailbox.fetch(22, || true)?,
            Some(BrokerFetch::Delivery(frame.clone()))
        );
        drop(mailbox);
        let mailbox = ChildInfoBrokerQueue::open(dir.path(), scope()?, &key)?;
        mailbox.sweep(100, false)?;
        assert_eq!(
            mailbox.fetch(100, || true)?,
            Some(BrokerFetch::ReceiptOnly(frame.clone()))
        );
        assert_eq!(mailbox.fetch(99, || true), Err(Error::Refused));
        let receipt = ChildInfoReceipt::from_frame(&frame, SealedChildInfoOutcome::Consumed, 101)
            .map_err(|_| Error::Refused)?;
        let transcript = receipt.signature_transcript().map_err(|_| Error::Refused)?;
        assert_eq!(sender.sign(&transcript, &mut signature)?, signature.len());
        let forged =
            SignedChildInfoReceipt::encode(receipt, &signature).map_err(|_| Error::Refused)?;
        assert_eq!(mailbox.settle(&forged, 101, || true), Err(Error::Refused));
        assert_eq!(
            recipient.sign(&transcript, &mut signature)?,
            signature.len()
        );
        let terminal =
            SignedChildInfoReceipt::encode(receipt, &signature).map_err(|_| Error::Refused)?;
        assert_eq!(
            mailbox.settle(&terminal, 102, || false),
            Err(Error::Refused)
        );
        mailbox.settle(&terminal, 102, || true)?;
        mailbox.settle(&terminal, 102, || true)?;
        assert!(mailbox.fetch(102, || true)?.is_none());
        assert_eq!(
            mailbox.receipt(digest, 102, || true)?.as_deref(),
            Some(terminal.as_slice())
        );

        let mut next = header;
        next.sequence = 1;
        next.message_id[0] ^= 1;
        next.issued_at_ms = 110;
        next.expires_at_ms = 200;
        let not_offered = signed_frame(&sender, &next, ciphertext)?;
        mailbox.deposit(&not_offered, 120, || true)?;
        let refused_receipt =
            ChildInfoReceipt::from_frame(&not_offered, SealedChildInfoOutcome::Consumed, 200)
                .map_err(|_| Error::Refused)?;
        recipient.sign(
            &refused_receipt
                .signature_transcript()
                .map_err(|_| Error::Refused)?,
            &mut signature,
        )?;
        let refused_receipt = SignedChildInfoReceipt::encode(refused_receipt, &signature)
            .map_err(|_| Error::Refused)?;
        assert_eq!(
            mailbox.settle(&refused_receipt, 200, || true),
            Err(Error::Refused)
        );
        drop(mailbox);
        let mailbox = ChildInfoBrokerQueue::open(dir.path(), scope()?, &key)?;
        assert_eq!(mailbox.fetch(199, || true), Err(Error::Refused));
        mailbox.sweep(200, false)?;
        assert!(
            mailbox
                .load()?
                .slots
                .iter()
                .all(|row| row.ciphertext.is_none())
        );
        assert!(mailbox.fetch(200, || true)?.is_none());
        let before_retirement = std::fs::read(dir.path().join(STATE))?;
        mailbox.sweep(201, true)?;
        assert!(mailbox.load()?.slots.is_empty());
        drop(mailbox);

        std::fs::write(dir.path().join(STATE), before_retirement)?;
        let retired = ChildInfoBrokerQueue::open_or_provision(dir.path(), scope()?, &key)?;
        assert_eq!(retired.fetch(202, || true), Err(Error::Refused));
        retired.sweep(202, false)?;
        assert!(retired.load()?.slots.is_empty());
        drop(retired);
        std::fs::remove_file(dir.path().join(STATE))?;
        assert_eq!(
            ChildInfoBrokerQueue::open_or_provision(dir.path(), scope()?, &key).err(),
            Some(Error::Storage)
        );
        Ok(())
    }
}
