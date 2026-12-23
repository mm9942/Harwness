//! Worker-owned, explicitly provisioned sealed completion information.

use std::{
    fs::File,
    io::Read as _,
    num::{NonZeroU32, NonZeroU64},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use harw_config::infrastructure_toml::InfrastructureSection;
use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath, open_dir_nofollow,
};
use harw_job_runtime::{JobClaim, JobKind, JobOutcome, StoredJob};
use harw_node_transport::{AuthHubNodeSigner, LocalNode, NodeIdentity, node_key_fingerprint};
use harw_onion::{
    OnionClient, OnionClientConfig, OnionLocator, OnionServiceId,
    rotation::{LocatorGeneration, LocatorVersion},
};
use harw_protocol::e2ee::{
    SealedControlPlane,
    child_info::{
        CHILD_INFO_MAX_LIFETIME_MS, CHILD_INFO_MAX_TEXT_BYTES, SEALED_CHILD_INFO_CHANNEL,
        SEALED_CHILD_INFO_OPERATION, SealedChildInfo,
    },
    context::{ControlFence, SealedControlContext},
    credential::{EndpointKeyReference, EndpointRole, MESSAGE_PUBLIC_KEY_BYTES},
};
use harw_protocol::internal_probe::runtime::RuntimeAttempt;
use harw_session_remote::{
    ConnectCancellation,
    endpoint_credentials::{
        ChildInfoDestination, EndpointEnrollment, EndpointIssuerPin, EndpointScope, EndpointUse,
        SealedChildInfoOutbox, SealedChildInfoOutboxStatus, SealedMessageSigner,
        VerifiedEndpointCredential,
    },
    internal_probe::{
        BrokerChildInfoSender, ChildInfoBrokerTarget, DirectChildInfoSender, InternalProbeDialer,
        InternalProbeTarget,
    },
};
use harw_session_store::JobStore;
use harw_types::{ContentDigest, NodeId, SessionId, WorkId};
use serde::Deserialize;
use tokio::{
    sync::{Mutex, watch},
    time::Instant,
};
use zeroize::Zeroizing;

#[path = "child_info_sender/channels.rs"]
mod channels;
#[path = "child_info_sender/enrollment.rs"]
mod enrollment;
#[path = "child_info_sender/maintenance.rs"]
mod maintenance;
#[allow(dead_code, reason = "no reviewed transport carries sealed objects yet")]
#[path = "child_info_sender/object.rs"]
mod object;
pub(crate) use maintenance::sender_journal;

const CONFIG_ENV: &str = "HARW_WORKER_CHILD_INFO_CONFIG";
const MAX_CONFIG_BYTES: u64 = 256 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const FINAL_SEND_WINDOW: Duration = Duration::from_secs(2);
const RECOVERY_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    infrastructure: InfrastructureSection,
    issuer: String,
    issuer_version: NonZeroU32,
    deployment: String,
    tenant: String,
    workspace: String,
    execution_session: SessionId,
    context_id: ContentDigest,
    work_id: String,
    attempt: NonZeroU32,
    owner_epoch: NonZeroU64,
    grant_revision: NonZeroU64,
    policy_revision: NonZeroU64,
    lease_commitment: ContentDigest,
    runtime: Option<RuntimeAttempt>,
    valid_until_ms: NonZeroU64,
    #[serde(default)]
    outbox: PathBuf,
    #[serde(default)]
    checkpoint_floor: PathBuf,
    outbound_directory: PathBuf,
    sender: Enrollment,
    recipient: Enrollment,
    route: RouteSettings,
    /// Optional, independently provisioned fixed Internal operations.
    channels: Option<PathBuf>,
    /// One exact AuthHub key that replaces `sender-signing.seed`. Sealed route only.
    #[serde(default)]
    signing_key: Option<EndpointKeyReference>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Enrollment {
    session: SessionId,
    node: NodeId,
    transport_key: ContentDigest,
    credential: ContentDigest,
    signing_version: NonZeroU32,
    recipient_version: NonZeroU32,
    revision: NonZeroU64,
    role: Role,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Role {
    Owner,
    Runtime {
        instance: String,
        work_id: String,
        attempt: NonZeroU32,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteSettings {
    mode: RouteMode,
    service: String,
    locator: String,
    generation: u64,
    node: NodeId,
    fingerprint: ContentDigest,
    mailbox: Option<ContentDigest>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RouteMode {
    Direct,
    Broker,
}

enum Route {
    Direct(InternalProbeTarget),
    Broker(ChildInfoBrokerTarget),
}

impl Grant {
    fn scope(&self) -> EndpointScope<'_> {
        EndpointScope {
            deployment: &self.deployment,
            tenant: &self.tenant,
            plane: SealedControlPlane::AgentInternal,
        }
    }

    fn context(&self) -> SealedControlContext<'_> {
        SealedControlContext {
            context_id: *self.context_id.as_bytes(),
            plane: SealedControlPlane::AgentInternal,
            deployment: &self.deployment,
            tenant: &self.tenant,
            workspace: &self.workspace,
            channel: SEALED_CHILD_INFO_CHANNEL,
            operation: SEALED_CHILD_INFO_OPERATION,
            sender_credential: self.sender.credential,
            recipient_credential: self.recipient.credential,
            sender_signing_version: self.sender.signing_version,
            recipient_kem_version: self.recipient.recipient_version,
            grant_revision: self.grant_revision,
            policy_revision: self.policy_revision,
            fence: ControlFence::Work {
                work_id: &self.work_id,
                attempt: self.attempt,
                owner_epoch: self.owner_epoch,
            },
        }
    }

    /// Attempt channels sign direct proofs, which no key reference may do.
    fn admits_signer(&self) -> bool {
        self.signing_key.is_none() || self.channels.is_none()
    }

    fn local_work(&self) -> &str {
        self.runtime
            .as_ref()
            .map_or(self.work_id.as_str(), |runtime| runtime.work_id.as_str())
    }

    fn local_attempt(&self) -> u32 {
        self.runtime
            .as_ref()
            .map_or(self.attempt, |runtime| runtime.attempt)
            .get()
    }

    fn local_epoch(&self) -> u64 {
        self.runtime
            .as_ref()
            .map_or(self.grant_revision, |runtime| runtime.epoch)
            .get()
    }

    fn local_commitment(&self) -> ContentDigest {
        self.runtime
            .as_ref()
            .map_or(self.lease_commitment, |runtime| runtime.lease_commitment)
    }

    fn names_worker(&self, work_id: &WorkId) -> bool {
        let work = match &self.recipient.role {
            Role::Owner => &self.sender.role,
            role @ Role::Runtime { .. } => role,
        };
        matches!(self.sender.role, Role::Runtime { .. })
            && matches!(work, Role::Runtime { work_id, attempt, .. }
                if work_id == &self.work_id && *attempt == self.attempt)
            && self.execution_session == super::durable_job_session_id(work_id)
            && self.local_work() == work_id.as_str()
            && (self.runtime.is_none() || self.channels.is_some())
    }

    fn matches_claim(&self, claim: &JobClaim) -> bool {
        self.names_worker(&claim.job.id)
            && claim.job.kind == JobKind::Worker
            && claim.job.attempts.checked_add(1) == Some(self.local_attempt())
            && self.local_epoch() == claim.token.epoch
            && self.local_commitment() == claim.token.endpoint_commitment()
            && self.tenant == claim.scope.tenant().as_str()
            && self.workspace == claim.scope.workspace().as_str()
    }

    fn matches_record(&self, record: &StoredJob) -> bool {
        record.job.kind == JobKind::Worker
            && self.local_work() == record.job.id.as_str()
            && self.tenant == record.scope.tenant().as_str()
            && self.workspace == record.scope.workspace().as_str()
    }
}

impl Enrollment {
    fn verify_for<'wire>(
        &self,
        grant: &Grant,
        issuer: &EndpointIssuerPin<'_>,
        wire: &'wire [u8],
        now: u64,
        purpose: EndpointUse,
    ) -> Option<VerifiedEndpointCredential<'wire>> {
        let owner_epoch = grant.owner_epoch.get();
        let role = match &self.role {
            Role::Owner => EndpointRole::Owner { epoch: owner_epoch },
            Role::Runtime {
                instance,
                work_id,
                attempt,
            } => EndpointRole::Runtime {
                instance: instance.clone(),
                work_id: work_id.clone(),
                attempt: attempt.get(),
                owner_epoch,
            },
        };
        issuer
            .verify(
                wire,
                &EndpointEnrollment {
                    scope: grant.scope(),
                    credential_digest: self.credential,
                    logical_id: self.session.as_str(),
                    node_id: &self.node,
                    transport_fingerprint: *self.transport_key.as_bytes(),
                    role: &role,
                    recipient_version: self.recipient_version,
                    signing_version: self.signing_version,
                    enrollment_revision: self.revision.get(),
                    policy_revision: grant.policy_revision.get(),
                    valid_until_ms: grant.valid_until_ms.get(),
                },
                purpose,
                now,
            )
            .ok()
    }
}

impl RouteSettings {
    fn target(&self, grant: &Grant, public: Vec<u8>) -> Option<Route> {
        let fingerprint = node_key_fingerprint(&public)?;
        if fingerprint != *self.fingerprint.as_bytes()
            || self.node == grant.sender.node
            || self.fingerprint == grant.sender.transport_key
        {
            return None;
        }
        let target = InternalProbeTarget::new(
            OnionServiceId::new(self.service.clone()).ok()?,
            LocatorVersion::new(
                LocatorGeneration::new(self.generation).ok()?,
                self.locator.parse::<OnionLocator>().ok()?,
            ),
            self.node.clone(),
            public,
        )
        .ok()?;
        match (&self.mode, self.mailbox) {
            (RouteMode::Direct, None)
                if self.node == grant.recipient.node
                    && self.fingerprint == grant.recipient.transport_key =>
            {
                Some(Route::Direct(target))
            }
            (RouteMode::Broker, Some(mailbox))
                if self.node != grant.recipient.node
                    && self.fingerprint != grant.recipient.transport_key =>
            {
                ChildInfoBrokerTarget::new(target, *mailbox.as_bytes())
                    .ok()
                    .map(Route::Broker)
            }
            _ => None,
        }
    }
}

struct Pin {
    path: PathBuf,
    revision: (u64, u64, u64, i64, i64, i64, i64),
}

impl Pin {
    fn read(path: &Path, limit: u64) -> Option<(Self, Zeroizing<Vec<u8>>)> {
        let file = Self::open(path)?;
        let revision = Self::revision(&file)?;
        let pin = Self {
            path: path.to_owned(),
            revision,
        };
        let mut bytes = Zeroizing::new(Vec::new());
        file.take(limit + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() as u64 <= limit && pin.current()).then_some((pin, bytes))
    }

    fn open(path: &Path) -> Option<File> {
        let root = open_dir_nofollow(Path::new("/")).ok()?;
        let file = open_beneath(
            root.as_fd(),
            path.strip_prefix("/").ok()?,
            OpenMode::read_only(),
        )
        .ok()?;
        ensure_private_regular(&file).ok()?;
        (file.metadata().ok()?.nlink() == 1).then_some(file)
    }

    fn revision(file: &File) -> Option<(u64, u64, u64, i64, i64, i64, i64)> {
        let m = file.metadata().ok()?;
        Some((
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        ))
    }

    fn current(&self) -> bool {
        Self::open(&self.path).and_then(|file| Self::revision(&file)) == Some(self.revision)
    }
}

fn is_absent(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

fn private_directory(path: &Path) -> Option<(u64, u64)> {
    let dir = File::from(open_dir_nofollow(path).ok()?);
    ensure_owned_directory(&dir).ok()?;
    let data = dir.metadata().ok()?;
    (path.is_absolute() && data.mode() & 0o077 == 0).then_some((data.dev(), data.ino()))
}

struct Policy {
    endpoint_approval: Option<harw_session_remote::endpoint_credentials::EndpointApprovalPin>,
    grant: Grant,
    pins: Vec<Pin>,
    work_id: WorkId,
    jobs: Arc<JobStore>,
    jobs_identity: (u64, u64),
    cancellation: watch::Receiver<bool>,
    withdrawn: AtomicBool,
    observed_ms: u64,
    observed_at: Instant,
}

impl Policy {
    fn time(&self) -> Option<u64> {
        let elapsed = u64::try_from(self.observed_at.elapsed().as_millis()).ok()?;
        let now = unix_ms()?.max(self.observed_ms.saturating_add(elapsed));
        (now < self.grant.valid_until_ms.get()).then_some(now)
    }

    fn custody_current(&self) -> bool {
        if self
            .endpoint_approval
            .as_ref()
            .is_some_and(|pin| !pin.current())
        {
            return false;
        }
        !self.withdrawn.load(Ordering::Acquire)
            && !*self.cancellation.borrow()
            && self.cancellation.has_changed().is_ok()
            && self.time().is_some()
            && private_directory(self.jobs.root()) == Some(self.jobs_identity)
            && self.pins.iter().all(Pin::current)
    }

    fn current(&self) -> bool {
        let current = self.custody_current()
            && self.jobs.get(&self.work_id).is_ok_and(|record| {
                self.grant.matches_record(&record)
                    && record.admits_endpoint_attempt(
                        self.grant.local_attempt(),
                        self.grant.local_epoch(),
                        self.grant.local_commitment(),
                        jiff::Timestamp::now(),
                    )
            })
            && self.custody_current();
        if !current {
            self.withdrawn.store(true, Ordering::Release);
        }
        current
    }

    fn with_lease<T>(&self, effect: impl FnOnce() -> T) -> Option<T> {
        if !self.custody_current() {
            return None;
        }
        self.jobs
            .with_admitted_endpoint_attempt(
                &self.work_id,
                self.grant.local_attempt(),
                self.grant.local_epoch(),
                self.grant.local_commitment(),
                |record| (self.custody_current() && self.grant.matches_record(record)).then(effect),
            )
            .ok()
            .flatten()
            .flatten()
    }
}

struct Credentials {
    issuer: [u8; MESSAGE_PUBLIC_KEY_BYTES],
    sender: Vec<u8>,
    recipient: Vec<u8>,
    signer: SealedMessageSigner,
}

impl Credentials {
    fn resolve(
        &self,
        grant: &Grant,
        now: u64,
    ) -> Option<(
        VerifiedEndpointCredential<'_>,
        VerifiedEndpointCredential<'_>,
    )> {
        self.resolve_for(grant, now, EndpointUse::SealedControl)
    }

    fn resolve_for(
        &self,
        grant: &Grant,
        now: u64,
        purpose: EndpointUse,
    ) -> Option<(
        VerifiedEndpointCredential<'_>,
        VerifiedEndpointCredential<'_>,
    )> {
        let issuer = EndpointIssuerPin::from_public_key(
            grant.scope(),
            &grant.issuer,
            grant.issuer_version,
            &self.issuer,
        )
        .ok()?;
        Some((
            grant
                .sender
                .verify_for(grant, &issuer, &self.sender, now, purpose)?,
            grant
                .recipient
                .verify_for(grant, &issuer, &self.recipient, now, purpose)?,
        ))
    }
}

struct Sender {
    policy: Arc<Policy>,
    credentials: Credentials,
    local: LocalNode,
    route: Route,
    onion: OnionClient,
    sealed: Option<SealedCompletion>,
    channels: Option<channels::Outbound>,
    dispatch: Mutex<()>,
}

struct SealedCompletion {
    outbox: Arc<SealedChildInfoOutbox>,
    operation: [u8; 16],
    had_prior: bool,
}

pub(super) struct Mounted {
    sender: Arc<Sender>,
    stop: ConnectCancellation,
    direct: Option<channels::Completion>,
}

impl Drop for Mounted {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

pub(super) async fn mount(
    claim: &JobClaim,
    jobs: Arc<JobStore>,
    cancellation: watch::Receiver<bool>,
) -> Result<Option<Mounted>, ()> {
    let slot = std::env::var_os(enrollment::ENV)
        .map(|root| enrollment::Slot::select(Path::new(&root), claim))
        .transpose()?
        .flatten();
    let (path, required) = if let Some(slot) = slot {
        (
            slot.grant(claim, &jobs, cancellation.clone())
                .await
                .ok_or(())?,
            true,
        )
    } else if let Some(path) = std::env::var_os(CONFIG_ENV) {
        (PathBuf::from(path), false)
    } else {
        return Ok(None);
    };
    let claim = claim.clone();
    let sender = tokio::task::spawn_blocking(move || {
        let mode = if required {
            SenderMount::Commissioned(&claim)
        } else {
            SenderMount::Claimed(&claim)
        };
        Sender::open(&path, mode, jobs, cancellation)
    })
    .await
    .ok()
    .flatten();
    let Some(sender) = sender.filter(|sender| sender.policy.current()) else {
        return if required { Err(()) } else { Ok(None) };
    };
    let sender = Arc::new(sender);
    let stop = ConnectCancellation::new();
    let direct = channels::start(sender.clone(), stop.clone(), false);
    if sender.sealed.is_none() {
        return Ok(Some(Mounted {
            sender,
            stop,
            direct,
        }));
    }
    tokio::spawn({
        let sender = sender.clone();
        let stop = stop.clone();
        async move {
            loop {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => return,
                    settled = sender.retry(&stop, REQUEST_TIMEOUT) => {
                        if !settled {
                            return;
                        }
                    }
                }
                tokio::select! {
                    biased;
                    () = stop.cancelled() => return,
                    () = tokio::time::sleep(RECOVERY_INTERVAL) => {}
                }
            }
        }
    });
    Ok(Some(Mounted {
        sender,
        stop,
        direct,
    }))
}

/// Own a receipt-only recovery loop for an earlier process's still-live
/// claim. The production worker retains this guard until shutdown.
pub(super) struct ReceiptRecovery(ConnectCancellation);

impl Drop for ReceiptRecovery {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub(super) fn recover_on_start(
    jobs: Arc<JobStore>,
    shutdown: watch::Receiver<bool>,
) -> Option<ReceiptRecovery> {
    let path = PathBuf::from(std::env::var_os(CONFIG_ENV)?);
    let cancel = ConnectCancellation::new();
    tokio::spawn({
        let stop = cancel.clone();
        let mut shutdown = shutdown;
        async move {
            let mount = tokio::task::spawn_blocking({
                let shutdown = shutdown.clone();
                move || Sender::open(&path, SenderMount::ReceiptRecovery, jobs, shutdown)
            });
            let sender = tokio::select! {
                biased;
                () = stop.cancelled() => return,
                _ = shutdown.wait_for(|requested| *requested) => return,
                result = mount => match result {
                    Ok(Some(sender)) => Arc::new(sender),
                    _ => return,
                },
            };
            // The recovery guard retains cancellation. Dropping this
            // completion port cannot authorize any new result delivery.
            let _recovery = channels::start(sender.clone(), stop.clone(), true);
            if sender.sealed.is_none() {
                return;
            }
            loop {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => return,
                    _ = shutdown.wait_for(|requested| *requested) => {
                        stop.cancel();
                        return;
                    }
                    keep_polling = sender.reconcile_retained_receipt(&stop) => {
                        if !keep_polling {
                            return;
                        }
                    }
                }
                tokio::select! {
                    biased;
                    () = stop.cancelled() => return,
                    _ = shutdown.wait_for(|requested| *requested) => return,
                    () = tokio::time::sleep(RECOVERY_INTERVAL) => {}
                }
            }
        }
    });
    Some(ReceiptRecovery(cancel))
}

impl Mounted {
    /// Stage only the existing, persisted final assistant text for this
    /// configured worker. Delivery cannot change the job outcome.
    pub(super) async fn publish_completed(mut self, outcome: &JobOutcome, remaining: Duration) {
        let JobOutcome::Succeeded { result } = outcome else {
            return;
        };
        let Some(text) = result.get("assistant").and_then(serde_json::Value::as_str) else {
            return;
        };
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if let Some(direct) = self.direct.take() {
            direct.finish(text, remaining).await;
        } else {
            self.publish_child_info(text).await;
        }
    }

    async fn publish_child_info(&self, text: &str) {
        if text.len() > CHILD_INFO_MAX_TEXT_BYTES
            || self
                .sender
                .sealed
                .as_ref()
                .is_none_or(|sealed| sealed.had_prior)
        {
            return;
        }
        let text = text.to_owned();
        let sender = self.sender.clone();
        let completion = self.stop.child_token();
        let stop = completion.clone();
        let staged = tokio::task::spawn_blocking(move || {
            if stop.is_cancelled() {
                return false;
            }
            sender.stage(&text, &stop)
        });
        let until = Instant::now() + FINAL_SEND_WINDOW;
        if matches!(tokio::time::timeout_at(until, staged).await, Ok(Ok(true))) {
            let timeout = until.saturating_duration_since(Instant::now());
            let _ = tokio::time::timeout_at(until, self.sender.retry(&completion, timeout)).await;
        }
        completion.cancel();
    }
}

#[derive(Clone, Copy)]
enum SenderMount<'a> {
    Claimed(&'a JobClaim),
    Commissioned(&'a JobClaim),
    ReceiptRecovery,
}

enum PendingSend {
    Submit([u8; 16]),
    Receipt,
}

/// One user-visible completion per logical attempt. Credential versions,
/// grant revisions and owner restarts can change the envelope, never this
/// operation. Preserve the legacy comparison for retained frames only.
fn completion_operation(grant: &Grant) -> Option<[u8; 16]> {
    let bytes = serde_json::to_vec(&(
        "harw.worker.sealed-completion/v2",
        &grant.deployment,
        &grant.tenant,
        &grant.workspace,
        &grant.issuer,
        &grant.sender.session,
        &grant.recipient.session,
        &grant.work_id,
        grant.attempt,
    ))
    .ok()?;
    let operation: [u8; 16] = ContentDigest::of(&bytes).as_bytes()[..16].try_into().ok()?;
    (operation != [0; 16]).then_some(operation)
}

fn legacy_message_id(context: ContentDigest) -> [u8; 16] {
    let mut legacy = [0; 16];
    let bytes = [
        b"harw:worker:sealed-completion:v1\0".as_slice(),
        context.as_bytes(),
    ]
    .concat();
    legacy.copy_from_slice(&ContentDigest::of(&bytes).as_bytes()[..16]);
    legacy
}

fn fresh_message_id(operation: [u8; 16]) -> Option<[u8; 16]> {
    let mut id = [0; 16];
    getrandom::fill(&mut id).ok()?;
    (id != [0; 16] && id != operation).then_some(id)
}

impl Sender {
    fn open(
        path: &Path,
        mode: SenderMount<'_>,
        jobs: Arc<JobStore>,
        cancellation: watch::Receiver<bool>,
    ) -> Option<Self> {
        let directory = path.parent()?;
        private_directory(directory)?;
        let (config_pin, raw) = Pin::read(path, MAX_CONFIG_BYTES)?;
        let grant: Grant = toml::from_str(std::str::from_utf8(&raw).ok()?).ok()?;
        let work_id = WorkId::try_from_str(grant.local_work()).ok()?;
        match mode {
            SenderMount::Commissioned(claim)
                if grant.runtime.is_none()
                    || grant.channels.is_none()
                    || !grant.matches_claim(claim) =>
            {
                return None;
            }
            SenderMount::Claimed(claim) if !grant.matches_claim(claim) => return None,
            SenderMount::ReceiptRecovery if !grant.names_worker(&work_id) => return None,
            _ => {}
        }
        let (transport_pin, transport) = Pin::read(
            &directory.join("sender-transport.pub"),
            harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN as u64,
        )?;
        let (route_pin, route_key) = Pin::read(
            &directory.join("route-transport.pub"),
            harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN as u64,
        )?;
        let (issuer_pin, issuer) = Pin::read(
            &directory.join("issuer.pub"),
            MESSAGE_PUBLIC_KEY_BYTES as u64,
        )?;
        let (sender_pin, sender) = Pin::read(&directory.join("sender.credential"), 8192)?;
        let (recipient_pin, recipient) = Pin::read(&directory.join("recipient.credential"), 8192)?;
        let signer_path = directory.join("sender-signing.seed");
        let (signer_pin, signer) = match &grant.signing_key {
            None => {
                let (pin, seed) = Pin::read(&signer_path, 32)?;
                let signer = SealedMessageSigner::from_seed(
                    grant.sender.signing_version,
                    seed.as_slice().try_into().ok()?,
                )
                .ok()?;
                (Some(pin), signer)
            }
            Some(reference) => {
                // Two possible sources of one key would leave its custody unclear.
                if !grant.admits_signer() || !is_absent(&signer_path) {
                    return None;
                }
                let signer = crate::admin::endpoint_credentials::service_signer(
                    reference,
                    grant.sender.signing_version,
                    &grant.infrastructure,
                )
                .ok()?;
                (None, signer)
            }
        };
        if node_key_fingerprint(&transport) != Some(*grant.sender.transport_key.as_bytes()) {
            return None;
        }
        let credentials = Credentials {
            issuer: issuer.as_slice().try_into().ok()?,
            sender: sender.to_vec(),
            recipient: recipient.to_vec(),
            signer,
        };
        let now = unix_ms()?;
        let context = grant.context().commitment().ok()?;
        let route = grant.route.target(&grant, route_key.to_vec())?;
        let (channels, endpoint_approval) = match &grant.channels {
            None => {
                if grant.outbox.as_os_str().is_empty()
                    || grant.checkpoint_floor.as_os_str().is_empty()
                {
                    return None;
                }
                use harw_session_remote::endpoint_credentials::{
                    ChildInfoJournal, EndpointApproval,
                };
                let (sender, recipient) = credentials.resolve(&grant, now)?;
                if grant.signing_key.is_some() && !credentials.signer.matches_credential(&sender) {
                    return None;
                }
                let pair = EndpointApproval::from_verified(
                    &grant.context(),
                    &sender,
                    &recipient,
                    &grant.outbox,
                    &grant.checkpoint_floor,
                    now,
                )
                .ok()?;
                let pin = ChildInfoJournal::Sender.pin_endpoints(path, &pair).ok()?;
                (None, Some(pin))
            }
            Some(path) => {
                if !matches!(route, Route::Direct(_))
                    || !matches!(grant.recipient.role, Role::Owner)
                {
                    return None;
                }
                credentials.resolve_for(&grant, now, EndpointUse::Direct)?;
                (
                    Some(channels::Outbound::load(
                        path,
                        &grant,
                        context,
                        jobs.root(),
                    )?),
                    None,
                )
            }
        };
        let hub = crate::secret_store::authhub_client(&grant.infrastructure).ok()?;
        let signer = AuthHubNodeSigner::for_service(
            Arc::new(crate::session_listener::HubSign(hub)),
            &grant.sender.node,
        )
        .ok()?
        .with_self_check(transport.to_vec())
        .ok()?;
        let local = LocalNode::new(
            NodeIdentity {
                node_id: grant.sender.node.clone(),
                key_ref: format!(
                    "{}/{}",
                    AuthHubNodeSigner::service_key_namespace(),
                    grant.sender.node.as_str()
                ),
                public_key: transport.to_vec(),
            },
            Arc::new(signer),
        );
        let state = grant.outbound_directory.join("state");
        let cache = grant.outbound_directory.join("cache");
        for directory in [&grant.outbound_directory, &state, &cache] {
            private_directory(directory)?;
        }
        let mut pins = vec![
            config_pin,
            transport_pin,
            route_pin,
            issuer_pin,
            sender_pin,
            recipient_pin,
        ];
        pins.extend(signer_pin);
        let policy = Arc::new(Policy {
            endpoint_approval,
            pins,
            jobs_identity: private_directory(jobs.root())?,
            grant,
            work_id,
            jobs,
            cancellation,
            withdrawn: AtomicBool::new(false),
            observed_ms: now,
            observed_at: Instant::now(),
        });
        let sealed = if let Some(channel) = &channels {
            if !policy.current()
                || (matches!(mode, SenderMount::ReceiptRecovery) && !channel.has_pending())
            {
                return None;
            }
            None
        } else {
            let operation = completion_operation(&policy.grant)?;
            let outbox = policy
                .with_lease(|| {
                    let outbox = SealedChildInfoOutbox::reconcile_interrupted(
                        &policy.grant.outbox,
                        &policy.grant.checkpoint_floor,
                        context,
                    )
                    .ok()?;
                    if matches!(mode, SenderMount::ReceiptRecovery)
                        && outbox.status().ok()? != SealedChildInfoOutboxStatus::Uncertain
                    {
                        return None;
                    }
                    Some(outbox)
                })
                .flatten()?;
            let had_prior = outbox.has_staged_history().ok()?;
            Some(SealedCompletion {
                outbox: Arc::new(outbox),
                operation,
                had_prior,
            })
        };
        let onion = OnionClient::launch(&OnionClientConfig::new(state, cache)).ok()?;
        Some(Self {
            policy,
            credentials,
            local,
            route,
            onion,
            sealed,
            channels,
            dispatch: Mutex::new(()),
        })
    }

    fn stage(&self, text: &str, stop: &ConnectCancellation) -> bool {
        let Some(sealed) = self.sealed.as_ref() else {
            return false;
        };
        self.policy
            .with_lease(|| {
                if stop.is_cancelled() || sealed.outbox.has_staged_history().ok()? {
                    return None;
                }
                let grant = &self.policy.grant;
                let now = self.policy.time()?;
                let (sender, recipient) = self.credentials.resolve(grant, now)?;
                let context = grant.context();
                let destination = ChildInfoDestination {
                    child: &grant.sender.session,
                    parent: &grant.recipient.session,
                    sender: &sender,
                    recipient: &recipient,
                    context: &context,
                };
                let info = SealedChildInfo::new(sealed.operation, text).ok()?;
                let expires = now
                    .saturating_add(CHILD_INFO_MAX_LIFETIME_MS)
                    .min(sender.valid_until_ms())
                    .min(recipient.valid_until_ms())
                    .min(grant.valid_until_ms.get());
                sealed
                    .outbox
                    .stage(
                        &destination,
                        &self.credentials.signer,
                        &info,
                        fresh_message_id(sealed.operation)?,
                        now,
                        expires,
                    )
                    .ok()
            })
            .flatten()
            .is_some()
    }

    async fn retry(&self, stop: &ConnectCancellation, timeout: Duration) -> bool {
        let Some(sealed) = self.sealed.as_ref() else {
            return false;
        };
        let _serial = self.dispatch.lock().await;
        let status = {
            let policy = self.policy.clone();
            let outbox = sealed.outbox.clone();
            let stop = stop.clone();
            let operation = sealed.operation;
            tokio::task::spawn_blocking(move || {
                if stop.is_cancelled() || !policy.current() {
                    return None;
                }
                policy
                    .with_lease(|| {
                        let status = outbox.status_after_unsent_expiry(policy.time()?).ok()?;
                        let id = if status == SealedChildInfoOutboxStatus::Ready {
                            let grant = &policy.grant;
                            let expected = SealedChildInfo::delivery_id_for(
                                &grant.sender.session,
                                &grant.recipient.session,
                                operation,
                            )
                            .ok()?;
                            let legacy = legacy_message_id(grant.context().commitment().ok()?);
                            Some(outbox.ready_message_for(&expected, Some(legacy)).ok()?)
                        } else {
                            None
                        };
                        Some((status, id))
                    })
                    .flatten()
            })
            .await
        };
        let Ok(Some((status, id))) = status else {
            return false;
        };
        let delivery = match (status, id) {
            (SealedChildInfoOutboxStatus::Ready, Some(id)) => PendingSend::Submit(id),
            (SealedChildInfoOutboxStatus::Uncertain, None) => PendingSend::Receipt,
            _ => return true,
        };
        self.dispatch_pending(delivery, stop, timeout).await
    }

    async fn reconcile_retained_receipt(&self, stop: &ConnectCancellation) -> bool {
        let Some(sealed) = self.sealed.as_ref() else {
            return false;
        };
        let policy = self.policy.clone();
        let outbox = sealed.outbox.clone();
        let cancelled = stop.clone();
        let unresolved = tokio::task::spawn_blocking(move || {
            if cancelled.is_cancelled() {
                return false;
            }
            policy
                .with_lease(|| {
                    outbox
                        .status()
                        .is_ok_and(|status| status == SealedChildInfoOutboxStatus::Uncertain)
                })
                .unwrap_or(false)
        })
        .await
        .unwrap_or(false);
        unresolved
            && self
                .dispatch_pending(PendingSend::Receipt, stop, REQUEST_TIMEOUT)
                .await
    }

    async fn dispatch_pending(
        &self,
        delivery: PendingSend,
        stop: &ConnectCancellation,
        timeout: Duration,
    ) -> bool {
        let Some(sealed) = self.sealed.as_ref() else {
            return false;
        };
        let Some(now) = self.policy.time() else {
            return false;
        };
        let grant = &self.policy.grant;
        let Some((sender, recipient)) = self.credentials.resolve(grant, now) else {
            return false;
        };
        let context = grant.context();
        let destination = ChildInfoDestination {
            child: &grant.sender.session,
            parent: &grant.recipient.session,
            sender: &sender,
            recipient: &recipient,
            context: &context,
        };
        let endpoint_deadline = sender.valid_until_ms().min(recipient.valid_until_ms());
        let policy = self.policy.clone();
        let cancellation = stop.clone();
        let current = move || {
            !cancellation.is_cancelled()
                && policy.time().is_some_and(|now| now < endpoint_deadline)
                && policy.current()
        };
        let dialer = InternalProbeDialer::Onion(&self.onion);
        match &self.route {
            Route::Direct(target) => {
                let Ok(sender) = DirectChildInfoSender::new(&dialer, target, &self.local) else {
                    return false;
                };
                match delivery {
                    PendingSend::Submit(id) => {
                        let _ = sender
                            .submit_pending(
                                &sealed.outbox,
                                &destination,
                                id,
                                timeout,
                                stop,
                                current,
                            )
                            .await;
                    }
                    PendingSend::Receipt => {
                        let _ = sender
                            .reconcile_pending(
                                sealed.outbox.clone(),
                                &destination,
                                timeout,
                                stop,
                                current,
                            )
                            .await;
                    }
                }
            }
            Route::Broker(target) => {
                let Ok(sender) = BrokerChildInfoSender::new(&dialer, target, &self.local) else {
                    return false;
                };
                match delivery {
                    PendingSend::Submit(id) => {
                        let _ = sender
                            .submit_pending(
                                &sealed.outbox,
                                &destination,
                                id,
                                timeout,
                                stop,
                                current,
                            )
                            .await;
                    }
                    PendingSend::Receipt => {
                        let _ = sender
                            .reconcile_pending(
                                sealed.outbox.clone(),
                                &destination,
                                timeout,
                                stop,
                                current,
                            )
                            .await;
                    }
                }
            }
        }
        true
    }
}

fn unix_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

#[cfg(test)]
mod tests {
    use harw_protocol::e2ee::credential::EndpointKeyPurpose;

    use super::*;

    fn grant(options: &str) -> Option<Grant> {
        let digest = ContentDigest::of(b"fixture");
        toml::from_str(&format!(
            r#"
issuer = "fixture"
issuer_version = 1
deployment = "test"
tenant = "tenant"
workspace = "workspace"
execution_session = "local-executor"
context_id = "{digest}"
work_id = "work"
attempt = 1
owner_epoch = 1
grant_revision = 1
policy_revision = 1
lease_commitment = "{digest}"
valid_until_ms = 9
outbound_directory = "/unused"
{options}
[infrastructure]
[sender]
session = "child"
node = "source"
transport_key = "{digest}"
credential = "{digest}"
signing_version = 1
recipient_version = 1
revision = 1
role = {{ kind = "runtime", instance = "worker", work_id = "work", attempt = 1 }}
[recipient]
session = "parent"
node = "target"
transport_key = "{digest}"
credential = "{digest}"
signing_version = 1
recipient_version = 1
revision = 1
role = {{ kind = "owner" }}
[route]
mode = "direct"
service = "fixture"
locator = "unused"
generation = 1
node = "target"
fingerprint = "{digest}"
"#
        ))
        .ok()
    }

    #[test]
    fn a_signing_key_reference_is_optional_and_always_names_a_version() {
        let digest = ContentDigest::of(b"public key");
        let reference = |purpose: &str, version: &str| {
            grant(&format!(
                r#"signing_key = {{ purpose = "{purpose}", key = "worker", {version} public_key = "{digest}" }}"#
            ))
        };
        assert!(grant("").is_some_and(|grant| grant.signing_key.is_none()));
        let admits = |grant: Option<Grant>| {
            grant
                .and_then(|grant| grant.signing_key)
                .is_some_and(|key| {
                    key.admits(EndpointKeyPurpose::SealedMessageSigning, NonZeroU32::MIN)
                })
        };
        assert!(admits(reference("sealed-message-signing", "version = 1,")));
        assert!(!admits(reference("sealed-message-signing", "version = 2,")));
        assert!(!admits(reference(
            "sealed-message-recipient",
            "version = 1,"
        )));
        for (purpose, version) in [
            ("sealed-message-signing", ""),
            ("sealed-message-signing", "version = 0,"),
            ("sealed-message-signing", "version = \"latest\","),
            ("node-identity", "version = 1,"),
        ] {
            assert!(reference(purpose, version).is_none(), "{purpose} {version}");
        }
    }

    #[test]
    fn a_signing_key_reference_excludes_attempt_channels() {
        let digest = ContentDigest::of(b"public key");
        let key = format!(
            r#"signing_key = {{ purpose = "sealed-message-signing", key = "worker", version = 1, public_key = "{digest}" }}"#
        );
        let channels = r#"channels = "/private/channels.toml""#;
        let admits = |options: &str| grant(options).map(|grant| grant.admits_signer());
        assert_eq!(admits(""), Some(true));
        assert_eq!(admits(&key), Some(true));
        assert_eq!(admits(channels), Some(true));
        assert_eq!(admits(&format!("{key}\n{channels}")), Some(false));
    }

    #[test]
    fn only_a_missing_seed_counts_as_absent() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let seed = directory.path().join("sender-signing.seed");
        assert!(is_absent(&seed));
        // A dangling link still occupies the name.
        std::os::unix::fs::symlink("/missing/seed", &seed)?;
        assert!(!is_absent(&seed));
        Ok(())
    }
}
