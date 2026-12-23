//! Native job-scoped worker mounts. A single foreground worker holds the
//! original signed owner receipt and an independently refreshed live stream.
use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use harw_agent_artifact::{ArtifactDigest, TransportProfile};
use harw_agent_dsl::{ir_v2::Budget, roles::AgentRoleId};
use harw_job_store::{RecordLock, RecordStore, StoreError};
use harw_node_transport::{LocalNode, OwnerProcessChannelBinding};
use harw_onion::{OnionClient, OnionClientConfig};
use harw_protocol::internal_probe::runtime::{
    Permit, Request, ResultBody, Route, Stage, WorkerOperation, WorkerProfile,
};
use harw_session_remote::{
    ConnectCancellation,
    endpoint_credentials::AttemptEndpoints,
    internal_probe::{AttemptChannel, InternalProbeDialer, InternalProbeTarget},
};
use harw_types::{
    ContentDigest, SessionId,
    cancel::{CancelReason, CancelToken},
};
use serde_json::json;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

use super::{Deployment, Pin, now_ms, refused};
use crate::{EmbeddedAgent, RuntimeResult, embedded::EffectiveRights};

mod identity;
mod messages;
mod model;
mod pins;
use identity::{Credentials, Settings, stores};
#[cfg(feature = "eop-agent-peer")]
mod peer;

// A cold Arti bootstrap and the independent AgentPeer publication share
// the approved worker wall budget. A warm acquisition is much shorter.
const BOOT: Duration = Duration::from_secs(240);
const FIRST_DIAL: Duration = Duration::from_secs(120);
const DIAL: Duration = Duration::from_secs(20);
const FRESH: Duration = Duration::from_secs(10);
const REFRESH: Duration = Duration::from_secs(3);

fn initial_headroom(start: Duration, confirmation: Duration) -> (bool, bool) {
    // The owner records the boot before its first confirmation. The second
    // channel therefore needs time for both exchanges, in that order.
    let one = AttemptChannel::EXCHANGE_TIMEOUT;
    (start > one, confirmation > one + one)
}

struct Owner {
    settings: Settings,
    credentials: Credentials,
    local: LocalNode,
    target: InternalProbeTarget,
    /// The owner address of this launch, compared with the own peer inlet.
    #[cfg(feature = "eop-agent-peer")]
    destination: harw_onion::rotation::LocatorVersion,
    onion: OnionClient,
    scope: ContentDigest,
    stop: ConnectCancellation,
}

impl Owner {
    async fn initial_channels(&self, lease: &Lease) -> Option<(AttemptChannel, AttemptChannel)> {
        let (control, coordination) = tokio::join!(
            self.connect(Route::AgentControl, lease, FIRST_DIAL),
            self.connect(Route::OwnerCoordination, lease, FIRST_DIAL)
        );
        let mut start = control?;
        let mut confirmation = coordination?;
        // Independent Tor circuits can become ready far apart. Replace only
        // an unused stream that aged while the other one was opening. Never
        // resubmit an operation or retry a failed negotiation.
        for _ in 0..2 {
            let (usable_start, usable_confirmation) = initial_headroom(
                start.remaining_lifetime(),
                confirmation.remaining_lifetime(),
            );
            if usable_start && usable_confirmation {
                break;
            }
            if !usable_start {
                drop(start);
                start = self.connect(Route::AgentControl, lease, DIAL).await?;
            }
            if !usable_confirmation {
                drop(confirmation);
                confirmation = self.connect(Route::OwnerCoordination, lease, DIAL).await?;
            }
        }
        start.binding()?;
        confirmation.binding()?;
        (initial_headroom(
            start.remaining_lifetime(),
            confirmation.remaining_lifetime(),
        ) == (true, true))
            .then_some((start, confirmation))
    }

    async fn connect(
        &self,
        route: Route,
        lease: &Lease,
        budget: Duration,
    ) -> Option<AttemptChannel> {
        lease.current_time()?;
        let budget = budget.min(lease.deadline.saturating_duration_since(Instant::now()));
        let channel = AttemptChannel::open(
            &InternalProbeDialer::Onion(&self.onion),
            &self.target,
            &self.local,
            self.scope,
            route,
            budget,
            &self.stop,
        )
        .await
        .ok()?;
        lease.current_time()?;
        Some(channel)
    }

    fn request(&self, index: usize, worker: Option<WorkerOperation>) -> Option<Request> {
        let mut request = self.settings.policy.request(self.scope, index, 0)?;
        request.worker = worker;
        self.settings
            .policy
            .admits(self.scope, &request)
            .then_some(request)
    }

    /// One signed exchange. Callers order it against the renewals, because
    /// the confirmation and the handoff already hold that lock.
    async fn send(
        &self,
        stream: &mut AttemptChannel,
        lease: &Lease,
        request: Request,
    ) -> Option<ResultBody> {
        let now = lease.current_time()?;
        let (runtime, owner) = self.credentials.resolve(&self.settings, now)?;
        let endpoints = AttemptEndpoints {
            runtime: &runtime,
            owner: &owner,
            signer: &self.credentials.signer,
        };
        let response = stream
            .send(request, &endpoints, || lease.current_time())
            .await
            .ok()?;
        Some(response.body)
    }

    async fn exchange(
        &self,
        stream: &mut AttemptChannel,
        lease: &Lease,
        request: Request,
        subject: &Request,
        expected: WorkerOperation,
    ) -> Option<()> {
        let ResultBody::Receipt { observation } = self.send(stream, lease, request).await? else {
            return None;
        };
        (observation.operation == subject.operation
            && observation.stage == Stage::Consumed
            && observation.evidence == Some(expected.commitment()?)
            && observation.work.is_none()
            && observation.choice.is_none())
        .then_some(())
    }

    async fn confirm(
        &self,
        stream: &mut AttemptChannel,
        lease: &Lease,
        start: Request,
    ) -> Option<()> {
        let _exchange = lease.exchange.lock().await;
        let WorkerOperation::Start { nonce } = start.worker? else {
            return None;
        };
        let query = WorkerOperation::Refresh {
            nonce,
            challenge: ContentDigest::of(SessionId::new().as_str().as_bytes()),
        };
        let sent = Instant::now();
        self.exchange(
            stream,
            lease,
            self.request(1, Some(query))?,
            &start,
            start.worker?,
        )
        .await?;
        let binding = stream.binding()?;
        if sent.elapsed() >= FRESH || !binding.is_live() {
            return None;
        }
        let mut status = lease.confirmed.lock().ok()?;
        if status
            .as_ref()
            .is_some_and(|(prior, at)| !prior.is_live() || at.elapsed() >= FRESH)
        {
            return None;
        }
        *status = Some((binding, sent));
        Some(())
    }
}

struct Lease {
    deployment: Deployment,
    session: SessionId,
    sandbox: std::path::PathBuf,
    sandbox_id: (u64, u64),
    task: ContentDigest,
    started: AtomicBool,
    model: model::Meter,
    route: model::ApprovedRoute,
    stop: CancelToken,
    deadline: Instant,
    valid_until_ms: u64,
    confirmed: Mutex<Option<(OwnerProcessChannelBinding, Instant)>>,
    // Keep renewal and the final handoff ordered within this lease. The
    // separate watchdog still expires the existing proof during both.
    exchange: tokio::sync::Mutex<()>,
    dispatch: mpsc::Sender<oneshot::Sender<()>>,
    roots: Vec<(std::path::PathBuf, [(u64, u64); 3])>,
    #[cfg(feature = "eop-agent-peer")]
    publication: std::sync::OnceLock<harw_onion::OnionPublication>,
}

impl Lease {
    fn current_time(&self) -> Option<u64> {
        let now = now_ms()?;
        (now < self.valid_until_ms
            && Instant::now() < self.deadline
            && !self.stop.is_cancelled()
            && self.deployment.current()
            && super::directory(&self.sandbox) == Some(self.sandbox_id)
            && self
                .roots
                .iter()
                .all(|(path, original)| stores(path).as_ref() == Some(original)))
        .then_some(now)
    }

    fn confirmed(&self) -> bool {
        self.current_time().is_some()
            && self.confirmed.lock().is_ok_and(|status| {
                status
                    .as_ref()
                    .is_some_and(|(channel, sent)| channel.is_live() && sent.elapsed() < FRESH)
            })
    }

    /// Whether the next renewal is not due yet. Optional exchanges start
    /// only then, so a renewal never waits behind one with an aged proof.
    fn renewed(&self) -> bool {
        self.confirmed.lock().is_ok_and(|status| {
            status
                .as_ref()
                .is_some_and(|(_, sent)| sent.elapsed() < REFRESH)
        })
    }

    fn ready(&self) -> bool {
        #[cfg(feature = "eop-agent-peer")]
        if self.deployment.selection.profile == TransportProfile::AgentPeer
            && !self
                .publication
                .get()
                .is_some_and(harw_onion::OnionPublication::is_live)
        {
            return false;
        }
        self.confirmed()
    }

    /// Ask the owning task for a new challenge response after the dispatch
    /// or handoff request and its budget have been checked.
    async fn confirm_effect(&self) -> Option<()> {
        if !self.ready() || !self.started.load(Ordering::Acquire) {
            return None;
        }
        let (ready, response) = oneshot::channel();
        self.dispatch.try_send(ready).ok()?;
        tokio::select! {
            biased;
            () = self.stop.cancelled() => None,
            result = tokio::time::timeout(FRESH, response) => {
                result.ok()?.ok()?;
                self.ready().then_some(())
            }
        }
    }
}

/// Weak evidence is scoped to one artifact, one exact prompt and a single
/// turn. It remains inert before full startup and after retirement.
#[derive(Clone, Debug)]
pub struct NetworkMountEvidence(Weak<Lease>);

impl PartialEq for NetworkMountEvidence {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl Eq for NetworkMountEvidence {}

impl NetworkMountEvidence {
    pub(crate) fn session(
        &self,
        agent: &EmbeddedAgent,
        home: &std::path::Path,
        workspace: &std::path::Path,
    ) -> Option<SessionId> {
        let lease = self.0.upgrade()?;
        (self.matches(agent) && home == lease.sandbox && workspace == lease.sandbox)
            .then(|| lease.session.clone())
    }

    pub(crate) fn matches(&self, agent: &EmbeddedAgent) -> bool {
        self.0.upgrade().is_some_and(|lease| {
            let selected = &lease.deployment.selection;
            agent
                .transport()
                .is_some_and(|m| m.profile == selected.profile)
                && agent.digest() == &selected.bundle
                && agent.root_id() == selected.agent
                && lease.ready()
        })
    }

    pub(crate) fn turn_token(&self, agent: &EmbeddedAgent, prompt: &str) -> Option<CancelToken> {
        let lease = self.0.upgrade()?;
        if !self.matches(agent)
            || ContentDigest::of(prompt.as_bytes()) != lease.task
            || lease.started.swap(true, Ordering::AcqRel)
            || !lease.ready()
        {
            return None;
        }
        Some(lease.stop.child())
    }
}

struct Launch {
    store: RecordStore<()>,
    _guard: RecordLock,
    slot: String,
    nonce: ContentDigest,
}

impl Launch {
    fn reserve(directory: &std::path::Path, scope: ContentDigest, lease: &Lease) -> Option<Self> {
        let store = RecordStore::create_ambient(directory).ok()?;
        let slot = scope.to_string();
        let guard = store.lock(&slot).ok()?;
        if store.read_sidecar("native_boot", &slot).ok()?.is_some() {
            return None;
        }
        let nonce = ContentDigest::of(SessionId::new().as_str().as_bytes());
        let this = Self {
            store,
            _guard: guard,
            slot,
            nonce,
        };
        this.note(lease, "reserved", None)?;
        Some(this)
    }

    fn note(&self, lease: &Lease, state: &str, outcome: Option<WorkerOperation>) -> Option<()> {
        let bytes = serde_json::to_vec(&json!({
            "version": 1, "scope": self.slot, "nonce": self.nonce, "state": state, "outcome": outcome
        })).ok()?;
        self.store
            .write_sidecar_checked("native_boot", &self.slot, &bytes, || {
                if lease.current_time().is_some() {
                    Ok(())
                } else {
                    Err(StoreError::Io(std::io::ErrorKind::PermissionDenied.into()))
                }
            })
            .ok()
    }
}

/// The only owner of the ephemeral transport, the refresh task and the
/// optional independently keyed peer inlet.
pub struct MountedNetworkWorker {
    owner: Arc<Owner>,
    lease: Arc<Lease>,
    launch: Launch,
    pace: Mutex<messages::Pace>,
    /// Lookup of parent messages and its own stop, only with the grant.
    inbox: Mutex<Option<(CancelToken, JoinHandle<()>)>>,
    pins: Option<Arc<tokio::sync::Mutex<pins::Pins>>>,
    /// Lookup of signed address records and its own stop, only with the grant.
    follow: Mutex<Option<(CancelToken, JoinHandle<()>)>>,
    handed_off: AtomicBool,
    refresh: Option<JoinHandle<()>>,
    watch: Option<JoinHandle<()>>,
    #[cfg(feature = "eop-agent-peer")]
    publisher: Option<harw_onion::OnionSupervisor>,
}

impl MountedNetworkWorker {
    /// Resolve the signed binary and operator selection, ask the enrolled
    /// owner for its unique start slot and wait for every required service.
    pub async fn mount(agent: EmbeddedAgent) -> RuntimeResult<(Self, EmbeddedAgent, String)> {
        tokio::time::timeout(BOOT, Self::open(agent))
            .await
            .ok()
            .flatten()
            .ok_or_else(refused)
    }

    async fn open(agent: EmbeddedAgent) -> Option<(Self, EmbeddedAgent, String)> {
        let profile = agent.transport()?.profile;
        if !matches!(
            profile,
            TransportProfile::AgentOutbound | TransportProfile::AgentPeer
        ) || agent.agent_ids().count() != 1
            || agent.root_ir().role != AgentRoleId::Worker
            || agent.rights().full_access
        {
            return None;
        }
        let (deployment, config, scope, keys, prompt) = tokio::task::spawn_blocking({
            let artifact = *agent.digest();
            let id = agent.root_id().to_owned();
            move || material(artifact, &id, profile)
        })
        .await
        .ok()??;
        let Permit::StartWorker {
            profile: requested,
            agent: ref name,
            artifact,
            task,
            max_tokens,
            max_seconds,
        } = *config.policy.grants.first()?
        else {
            return None;
        };
        if !matches!(
            (profile, requested),
            (
                TransportProfile::AgentOutbound,
                WorkerProfile::AgentOutbound
            ) | (TransportProfile::AgentPeer, WorkerProfile::AgentPeer)
        ) || name != agent.root_id()
            || artifact.as_bytes() != agent.digest().as_bytes()
            || ContentDigest::of(prompt.as_bytes()) != task
            || (config.peer.is_some() != (profile == TransportProfile::AgentPeer))
        {
            return None;
        }
        let agent = agent.with_rights(EffectiveRights {
            tools: BTreeSet::new(),
            network_hosts: BTreeSet::new(),
            network_open: false,
            write: false,
            shell: false,
            host: false,
            full_access: false,
            budget: Some(Budget {
                max_tokens: Some(max_tokens.get()),
                max_tool_calls: Some(0),
                max_wall_secs: Some(u64::from(max_seconds.get())),
                ..Budget::default()
            }),
        });
        let mut roots = vec![(config.directory.clone(), stores(&config.directory)?)];
        if let Some(peer) = &config.peer {
            let ids = stores(&peer.directory)?;
            if ids.iter().any(|id| roots[0].1.contains(id))
                || config.directory.starts_with(&peer.directory)
                || peer.directory.starts_with(&config.directory)
            {
                return None;
            }
            roots.push((peer.directory.clone(), ids));
        }
        let sandbox = config.directory.join("session");
        let sandbox_id = super::directory(&sandbox)?;
        if roots.iter().any(|(_, ids)| ids.contains(&sandbox_id)) {
            return None;
        }
        let valid_until_ms = config.policy.valid_until_ms.get();
        let route = model::ApprovedRoute::select(
            agent.root_id(),
            agent.root_ir().models.as_ref()?,
            &config.provider,
            &config.model,
        )?;
        let limits = agent.rights().budget.as_ref()?;
        let tokens = limits.max_tokens?.min(max_tokens.get());
        let seconds = limits.max_wall_secs?.min(u64::from(max_seconds.get()));
        if tokens == 0 || seconds == 0 {
            return None;
        }
        let ttl = Duration::from_millis(valid_until_ms.checked_sub(now_ms()?)?)
            .min(Duration::from_secs(seconds));
        let (dispatch, admissions) = mpsc::channel(1);
        let lease = Arc::new(Lease {
            deployment,
            session: config.policy.child.clone(),
            sandbox,
            sandbox_id,
            task,
            started: AtomicBool::new(false),
            model: model::Meter::new(tokens),
            route,
            stop: CancelToken::new(),
            deadline: Instant::now().checked_add(ttl)?,
            valid_until_ms,
            confirmed: Mutex::new(None),
            exchange: tokio::sync::Mutex::new(()),
            dispatch,
            roots,
            #[cfg(feature = "eop-agent-peer")]
            publication: std::sync::OnceLock::new(),
        });
        let launch = Launch::reserve(&config.directory, scope, &lease)?;
        let local = keys.local(&config).await?;
        let mut pins = pins::Pins::open(&config, &keys, &local)?;
        let root = config.directory.clone();
        let onion = tokio::task::spawn_blocking(move || {
            OnionClient::launch(&OnionClientConfig::new(
                root.join("state"),
                root.join("cache"),
            ))
        })
        .await
        .ok()?
        .ok()?;
        // The address is settled and chosen before the first attempt stream.
        // It stays the same until the handoff.
        if let Some(pins) = &mut pins {
            let left = lease.deadline.saturating_duration_since(Instant::now());
            pins.settle(&onion, &local, left, true, || {
                lease.current_time().is_some()
            })
            .await;
        }
        let destination = match &pins {
            Some(pins) => pins.destination(&config)?,
            None => config.outbound.version()?.1,
        };
        let target = keys.target(&config, destination.clone())?;
        let owner = Arc::new(Owner {
            settings: config,
            credentials: keys,
            local,
            target,
            #[cfg(feature = "eop-agent-peer")]
            destination,
            onion,
            scope,
            stop: ConnectCancellation::new(),
        });
        let operation = WorkerOperation::Start {
            nonce: launch.nonce,
        };
        let start = owner.request(0, Some(operation))?;
        let (mut init, mut lookup) = owner.initial_channels(&lease).await?;
        owner
            .exchange(&mut init, &lease, start, &start, operation)
            .await?;
        drop(init);
        owner.confirm(&mut lookup, &lease, start).await?;
        let refresh = tokio::spawn(refresh(
            owner.clone(),
            lease.clone(),
            lookup,
            start,
            admissions,
        ));
        let watch = tokio::spawn(watch(lease.clone()));
        let mut this = Self {
            owner,
            lease,
            launch,
            pace: Mutex::default(),
            inbox: Mutex::new(None),
            pins: pins.map(|pins| Arc::new(tokio::sync::Mutex::new(pins))),
            follow: Mutex::new(None),
            handed_off: AtomicBool::new(false),
            refresh: Some(refresh),
            watch: Some(watch),
            #[cfg(feature = "eop-agent-peer")]
            publisher: None,
        };
        if profile == TransportProfile::AgentPeer {
            #[cfg(feature = "eop-agent-peer")]
            {
                this.publisher = Some(peer::start(&this.owner, &this.lease).await?);
            }
            #[cfg(not(feature = "eop-agent-peer"))]
            return None;
        }
        if !this.lease.ready() {
            return None;
        }
        this.launch.note(&this.lease, "ready", None)?;
        let agent = agent
            .with_network_mount(NetworkMountEvidence(Arc::downgrade(&this.lease)))
            .ok()?;
        if this
            .owner
            .settings
            .policy
            .grants
            .contains(&Permit::WorkerMessages)
        {
            let stop = this.lease.stop.child();
            let task = tokio::spawn(messages::attend(
                this.owner.clone(),
                this.lease.clone(),
                this.launch.nonce,
                stop.clone(),
            ));
            this.inbox = Mutex::new(Some((stop, task)));
        }
        if let Some(pins) = this.pins.clone()
            && this
                .owner
                .settings
                .policy
                .grants
                .contains(&Permit::WorkerAddress)
        {
            let stop = this.lease.stop.child();
            let task = tokio::spawn(pins::follow(
                this.owner.clone(),
                this.lease.clone(),
                this.launch.nonce,
                pins,
                stop.clone(),
            ));
            this.follow = Mutex::new(Some((stop, task)));
        }
        Some((this, agent, prompt))
    }

    #[must_use]
    pub fn cancellation(&self) -> CancelToken {
        self.lease.stop.child()
    }

    /// Dedicated home and cwd for a tool-free, ephemeral worker session.
    #[must_use]
    pub fn session_directory(&self) -> &std::path::Path {
        &self.lease.sandbox
    }

    /// Optional status line for the parent, at most one per interval. It is
    /// dropped without the grant, on any failure and when time is short.
    pub async fn progress(&self, text: &str) {
        let cursor = self
            .pace
            .lock()
            .ok()
            .and_then(|mut pace| pace.admit(Instant::now()));
        if let Some(cursor) = cursor {
            let _ = self
                .owner
                .progress(&self.lease, self.launch.nonce, cursor, text)
                .await;
        }
    }

    /// The signed finish contains the digest and bounded usage only and is
    /// never repeated after an uncertain submission. With the `worker_body`
    /// grant the exact text of a completed turn is delivered before it, in
    /// idempotent pieces.
    pub async fn handoff(&self, text: &str, tokens: u64, completed: bool) -> RuntimeResult<()> {
        if !self.lease.started.load(Ordering::Acquire)
            || !self.lease.ready()
            || !self.lease.model.take(text, tokens, completed)
        {
            return Err(refused());
        }
        // The owner serves one exchange at a time and the finish is never
        // repeated, so no message or address lookup may still be open now.
        self.close_inbox().await;
        if completed {
            // Without the whole text the owner still settles the usage and
            // reports the answer as missing. The finish follows either way.
            let _ = self
                .owner
                .deliver(&self.lease, self.launch.nonce, text)
                .await;
        }
        let op = WorkerOperation::Finish {
            nonce: self.launch.nonce,
            outcome: ContentDigest::of(text.as_bytes()),
            tokens,
            completed,
        };
        let request = self.owner.request(2, Some(op)).ok_or_else(refused)?;
        let mut stream = self
            .owner
            .connect(Route::AgentHandoff, &self.lease, DIAL)
            .await
            .ok_or_else(refused)?;
        self.lease.confirm_effect().await.ok_or_else(refused)?;
        // A successful finish consumes the owner's live claim. A concurrent
        // renewal must not race that transition and cancel its in-flight
        // signed reply. Only this worker's own renewals wait here.
        let _exchange = self.lease.exchange.lock().await;
        if !self.lease.ready() {
            return Err(refused());
        }
        self.launch
            .note(&self.lease, "handing_off", Some(op))
            .ok_or_else(refused)?;
        self.owner
            .exchange(&mut stream, &self.lease, request, &request, op)
            .await
            .ok_or_else(refused)?;
        self.launch
            .note(&self.lease, "handed_off", Some(op))
            .ok_or_else(refused)?;
        self.handed_off.store(true, Ordering::Release);
        Ok(())
    }

    /// Ends the lookups of parent messages and of signed address records
    /// after their open exchange, which has its own short limit.
    async fn close_inbox(&self) {
        let tasks = [&self.inbox, &self.follow]
            .map(|slot| slot.lock().ok().and_then(|mut slot| slot.take()));
        for (stop, _) in tasks.iter().flatten() {
            stop.cancel(CancelReason::Shutdown);
        }
        for (_, task) in tasks.into_iter().flatten() {
            let _ = task.await;
        }
    }

    /// Stop issuing credentials before draining the peer and refresh tasks.
    /// After a successful handoff one bounded visit then settles the signed
    /// address records for the next launch.
    pub async fn shutdown(mut self) {
        self.retire();
        self.close_inbox().await;
        if let Some(task) = self.refresh.take() {
            let _ = task.await;
        }
        if let Some(task) = self.watch.take() {
            let _ = task.await;
        }
        #[cfg(feature = "eop-agent-peer")]
        if let Some(publisher) = self.publisher.take() {
            publisher.stop_and_join().await;
        }
        // The lease is already cancelled here. The deployment and its original
        // end still have to hold.
        if self.handed_off.load(Ordering::Acquire)
            && let Some(pins) = &self.pins
        {
            let lease = &self.lease;
            pins.lock()
                .await
                .settle(
                    &self.owner.onion,
                    &self.owner.local,
                    FIRST_DIAL,
                    false,
                    || {
                        lease.deployment.current()
                            && now_ms().is_some_and(|now| now < lease.valid_until_ms)
                    },
                )
                .await;
        }
    }

    fn retire(&self) {
        self.lease.stop.cancel(CancelReason::Shutdown);
        self.owner.stop.cancel();
    }
}

impl Drop for MountedNetworkWorker {
    fn drop(&mut self) {
        self.retire();
        if let Some(task) = &self.refresh {
            task.abort();
        }
        if let Some(task) = &self.watch {
            task.abort();
        }
        for slot in [&mut self.inbox, &mut self.follow] {
            if let Ok(slot) = slot.get_mut()
                && let Some((_, task)) = slot
            {
                task.abort();
            }
        }
    }
}

fn material(
    bundle: ArtifactDigest,
    agent: &str,
    profile: TransportProfile,
) -> Option<(Deployment, Settings, ContentDigest, Credentials, String)> {
    identity::provision::receive()?;
    let mut deployment = Deployment::load(&bundle, agent, profile).ok()?;
    let (settings, scope) = Settings::load(&mut deployment)?;
    let path = deployment.pins.first()?.path.parent()?.join("task.txt");
    let (pin, text) = Pin::read(&path, 16 * 1024)?;
    let prompt = String::from_utf8(text).ok()?;
    if prompt.trim().is_empty() || prompt.contains('\0') {
        return None;
    }
    deployment.pins.push(pin);
    let keys = Credentials::load(&mut deployment, &settings)?;
    Some((deployment, settings, scope, keys, prompt))
}

async fn confirm_due(
    owner: &Owner,
    lease: &Lease,
    stream: &mut AttemptChannel,
    start: Request,
    admissions: &mut mpsc::Receiver<oneshot::Sender<()>>,
) -> Option<()> {
    let admission = tokio::select! {
        biased;
        () = lease.stop.cancelled() => return None,
        request = admissions.recv() => Some(request?),
        () = tokio::time::sleep(REFRESH) => None,
    };
    if !lease.confirmed() {
        return None;
    }
    owner.confirm(stream, lease, start).await?;
    if let Some(ready) = admission {
        ready.send(()).ok()?;
    }
    Some(())
}

async fn refresh(
    owner: Arc<Owner>,
    lease: Arc<Lease>,
    mut stream: AttemptChannel,
    start: Request,
    mut admissions: mpsc::Receiver<oneshot::Sender<()>>,
) {
    'monitor: loop {
        if stream.remaining_lifetime() < Duration::from_secs(17) {
            // A new circuit can take longer than one lease freshness window.
            // Keep the old stream proving ownership during acquisition. Never
            // cancel a request already being signed or read on that stream.
            let dial = owner.connect(Route::OwnerCoordination, &lease, DIAL);
            tokio::pin!(dial);
            let mut next = loop {
                let admission = tokio::select! {
                    biased;
                    () = lease.stop.cancelled() => return,
                    result = &mut dial => match result {
                        Some(channel) => break channel,
                        None => break 'monitor,
                    },
                    pending = admissions.recv() => match pending {
                        Some(pending) => Some(pending),
                        None => break 'monitor,
                    },
                    () = tokio::time::sleep(REFRESH) => None,
                };
                if !lease.confirmed()
                    || owner.confirm(&mut stream, &lease, start).await.is_none()
                    || admission.is_some_and(|pending| pending.send(()).is_err())
                {
                    break 'monitor;
                }
            };
            if owner.confirm(&mut next, &lease, start).await.is_none() {
                break;
            }
            stream = next;
        } else if confirm_due(&owner, &lease, &mut stream, start, &mut admissions)
            .await
            .is_none()
        {
            break;
        }
    }
    lease.stop.cancel(CancelReason::LeaseLost);
}

async fn watch(lease: Arc<Lease>) {
    loop {
        tokio::select! {
            biased;
            () = lease.stop.cancelled() => return,
            () = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
        if !lease.confirmed() {
            break;
        }
        #[cfg(feature = "eop-agent-peer")]
        if lease
            .publication
            .get()
            .is_some_and(|publication| !publication.is_live())
        {
            break;
        }
    }
    lease.stop.cancel(CancelReason::LeaseLost);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_start_slot_is_spent_with_an_aged_confirmation_stream() {
        let full = AttemptChannel::LIFETIME;
        let one = AttemptChannel::EXCHANGE_TIMEOUT;
        assert_eq!(initial_headroom(full, full), (true, true));
        assert_eq!(initial_headroom(one, full), (false, true));
        assert_eq!(initial_headroom(full, one + one), (true, false));
        assert_eq!(initial_headroom(Duration::ZERO, one), (false, false));
    }
}
