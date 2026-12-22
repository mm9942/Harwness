//! Channel acquisition and fencing. Application operations are outside the
//! manager and are never retained or replayed here.

use std::collections::HashMap;
use std::future::Future;
#[cfg(feature = "onion")]
use std::hash::{Hash, Hasher};
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use harw_onion::rotation::{LocatorGeneration, LocatorVersion};
use harw_onion::{IsolationScope, OnionLocator, OnionServiceId};
use harw_protocol::channel::{CLIENT_ONION_SERVICE, ChannelFamily, ClientChannel};
use harw_types::NodeId;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::Instant;

use crate::{
    ConnectCancellation, ConnectFailure, ConnectFailureKind, ConnectOptions, ConnectStage,
    RemoteConnection,
};

const MAX_WAITERS_PER_CHANNEL: usize = 32;
const MAX_RECOVERY_ATTEMPTS: usize = 2;

/// One exact trusted logical scope and its current physical target. The two
/// key digests are authenticated by the selected transport. This structure
/// describes an intended route, never an authenticated peer or domain grant.
#[derive(Clone, Eq, Hash, PartialEq)]
pub struct ChannelKey {
    local_key: [u8; 32],
    peer: NodeId,
    peer_key: [u8; 32],
    locator: LocatorVersion,
    profile_revision: NonZeroU64,
    service: OnionServiceId,
    family: ChannelFamily,
    scope: IsolationScope,
    network_generation: NonZeroU64,
    #[cfg(feature = "onion")]
    carrier: Option<CarrierFence>,
    #[cfg(feature = "onion")]
    optional_route: Option<CarrierFence>,
}

/// Trusted application scope for one physical client channel.
#[derive(Clone, Copy)]
pub struct ClientChannelScope<'a> {
    pub profile_revision: NonZeroU64,
    pub locator_generation: LocatorGeneration,
    pub network_generation: NonZeroU64,
    pub purpose: &'a [u8],
}

impl std::fmt::Debug for ChannelKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ChannelKey")
            .field("family", &self.family)
            .field("network_generation", &self.network_generation)
            .finish_non_exhaustive()
    }
}

impl ChannelKey {
    pub fn client(
        local_key: [u8; 32],
        peer: NodeId,
        peer_key: [u8; 32],
        locator: OnionLocator,
        channel: ClientChannel,
        scope: ClientChannelScope<'_>,
        options: &ConnectOptions,
    ) -> Result<Self, ConnectFailure> {
        if scope.purpose.is_empty()
            || scope.purpose.len() > 256
            || channel.session_wire_route().is_none()
        {
            return Err(failure(ConnectFailureKind::Configuration));
        }
        let negotiated = serde_json::to_vec(&(
            &options.client_label,
            options.requested_caps,
            &options.features,
            options.limits.max_message_bytes,
            options.limits.max_frame_bytes,
            options.limits.attachment_buffer,
            options.limits.max_in_flight,
            options.limits.response_buffer,
            options.limits.max_attachments,
            options.limits.hello_timeout,
            options.limits.ping_interval,
            options.limits.idle_timeout,
        ))
        .map_err(|_| failure(ConnectFailureKind::Configuration))?;
        // Long, otherwise legal feature sets must not exceed the Onion
        // isolation label limit. All negotiated bounds participate in reuse.
        let negotiated = harw_types::ContentDigest::of(&negotiated);
        let mut label = Vec::with_capacity(scope.purpose.len() + 60);
        label.extend_from_slice(b"harw.client-channel.v1\0");
        label.extend_from_slice(&(scope.purpose.len() as u16).to_be_bytes());
        label.extend_from_slice(scope.purpose);
        label.extend_from_slice(negotiated.as_bytes());
        let isolation = IsolationScope::from_label(&label)
            .map_err(|_| failure(ConnectFailureKind::Configuration))?;
        Self::new(
            local_key,
            peer,
            peer_key,
            LocatorVersion::new(scope.locator_generation, locator),
            scope.profile_revision,
            OnionServiceId::new(CLIENT_ONION_SERVICE)
                .map_err(|_| failure(ConnectFailureKind::Configuration))?,
            ChannelFamily::Client(channel),
            isolation,
            scope.network_generation,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        local_key: [u8; 32],
        peer: NodeId,
        peer_key: [u8; 32],
        locator: LocatorVersion,
        profile_revision: NonZeroU64,
        service: OnionServiceId,
        family: ChannelFamily,
        scope: IsolationScope,
        network_generation: NonZeroU64,
    ) -> Result<Self, ConnectFailure> {
        if local_key == [0; 32] || peer_key == [0; 32] || local_key == peer_key {
            return Err(failure(ConnectFailureKind::Configuration));
        }
        Ok(Self {
            local_key,
            peer,
            peer_key,
            locator,
            profile_revision,
            service,
            family,
            scope,
            network_generation,
            #[cfg(feature = "onion")]
            carrier: None,
            #[cfg(feature = "onion")]
            optional_route: None,
        })
    }

    #[cfg(feature = "onion")]
    pub(crate) fn for_carrier(mut self, carrier: CarrierFence) -> Self {
        self.carrier = Some(carrier);
        self
    }

    #[cfg(feature = "onion")]
    pub(crate) fn with_optional_route(mut self, optional_route: CarrierFence) -> Self {
        self.optional_route = Some(optional_route);
        self
    }

    #[cfg(feature = "onion")]
    pub(crate) fn managed_liveness(&self, carrier: &CarrierFence) -> crate::ChannelLiveness {
        crate::ChannelLiveness::new(
            carrier.0.as_ref().clone(),
            self.optional_route
                .as_ref()
                .map(|route| route.0.as_ref().clone()),
        )
    }

    fn retired(&self) -> bool {
        #[cfg(feature = "onion")]
        if self
            .carrier
            .iter()
            .chain(&self.optional_route)
            .any(|fence| fence.0.is_cancelled())
        {
            return true;
        }
        false
    }

    fn dial_class(&self) -> DialClass {
        match self.family {
            ChannelFamily::Client(ClientChannel::Session) => DialClass::Session,
            ChannelFamily::Client(ClientChannel::JobControl | ClientChannel::DodAction) => {
                DialClass::Decision
            }
            _ => DialClass::Auxiliary,
        }
    }
}

/// Identity and liveness of one admitted route record in one managed scope.
#[cfg(feature = "onion")]
#[derive(Clone, Default, Eq)]
pub(crate) struct CarrierFence(Arc<tokio_util::sync::CancellationToken>);

#[cfg(feature = "onion")]
impl CarrierFence {
    pub(crate) fn liveness(&self) -> crate::ChannelLiveness {
        crate::ChannelLiveness::new(self.0.as_ref().clone(), None)
    }
}

#[cfg(feature = "onion")]
impl PartialEq for CarrierFence {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[cfg(feature = "onion")]
impl Hash for CarrierFence {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}

/// A transport adapter that owns its actual I/O and can stop it immediately.
pub trait ReusableChannel: Send + Sync + 'static {
    fn ended(&self) -> Option<ConnectFailureKind>;
    fn retire(&self);
}

impl ReusableChannel for RemoteConnection {
    fn ended(&self) -> Option<ConnectFailureKind> {
        if self.peer_revoked() {
            return Some(ConnectFailureKind::AuthorityRevoked);
        }
        self.require_live().err().map(|error| match error {
            harw_protocol::PortError::Protocol(_) => ConnectFailureKind::Protocol,
            _ => ConnectFailureKind::Unavailable,
        })
    }

    fn retire(&self) {
        self.abort_transport();
    }
}

/// Bounds retained streams, distinct simultaneous negotiations and idle time.
#[derive(Clone, Copy, Debug)]
pub struct ChannelLimits {
    pub channels: usize,
    pub parallel_dials: usize,
    pub idle: Duration,
}

impl Default for ChannelLimits {
    fn default() -> Self {
        Self {
            channels: 32,
            parallel_dials: 4,
            idle: Duration::from_secs(30),
        }
    }
}

/// One acquisition and cancellation owner for a selected network context.
/// Different profile revisions and channel families never share a socket.
pub struct ChannelManager<T: ReusableChannel>(Arc<Manager<T>>);

/// Custody of a key whose purpose was allocated uniquely to this owner.
/// Dropping it retires ready, in-flight, and terminal rows alike.
pub struct UniqueChannelLease<T: ReusableChannel> {
    manager: ChannelManager<T>,
    key: ChannelKey,
}

impl<T: ReusableChannel> UniqueChannelLease<T> {
    #[must_use]
    pub fn key(&self) -> &ChannelKey {
        &self.key
    }

    /// The caller still owns one live static Session. Admission, locator,
    /// purpose and manager are immutable. Only the platform network can
    /// advance, after the manager has already retired every older socket.
    #[cfg(feature = "onion")]
    pub(crate) fn retain_pinned_network(
        &mut self,
        manager: &ChannelManager<T>,
        channel: ClientChannel,
        key: &ChannelKey,
    ) -> Result<(), ConnectFailure> {
        if !Arc::ptr_eq(&self.manager.0, &manager.0)
            || channel.domain_route().is_none()
            || key.family != ChannelFamily::Client(channel)
            || key.carrier.is_some()
            || key.optional_route.is_some()
            || key.network_generation != manager.network_generation()
            || key.network_generation < self.key.network_generation
        {
            return Err(failure(ConnectFailureKind::Cancelled));
        }
        let mut current = self.key.clone();
        current.network_generation = key.network_generation;
        if &current != key {
            return Err(failure(ConnectFailureKind::Cancelled));
        }
        self.key = current;
        Ok(())
    }
}

impl<T: ReusableChannel> Drop for UniqueChannelLease<T> {
    fn drop(&mut self) {
        self.manager.retire(&self.key);
    }
}

impl<T: ReusableChannel> Clone for ChannelManager<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

struct Manager<T: ReusableChannel> {
    state: Mutex<State<T>>,
    slots: DialSlots,
    limits: ChannelLimits,
    jitter: AtomicUsize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DialClass {
    Session,
    Decision,
    Auxiliary,
}

#[derive(Clone)]
struct DialSlots {
    total: Arc<Semaphore>,
    auxiliary: Option<Arc<Semaphore>>,
    bulk: Option<Arc<Semaphore>>,
}

pub(crate) struct DialPermit {
    _total: OwnedSemaphorePermit,
    _auxiliary: Option<OwnedSemaphorePermit>,
    _bulk: Option<OwnedSemaphorePermit>,
}

impl DialSlots {
    async fn acquire(&self, class: DialClass) -> Result<DialPermit, ConnectFailure> {
        // Take the narrowest quota first. A blocked bulk request holds no
        // resources needed for a decision, a job stop or a client reconnect.
        let bulk = match self.bulk.as_ref().filter(|_| class == DialClass::Auxiliary) {
            Some(slots) => Some(slots.clone().acquire_owned().await),
            None => None,
        }
        .transpose()
        .map_err(|_| failure(ConnectFailureKind::Cancelled))?;
        let auxiliary = match self
            .auxiliary
            .as_ref()
            .filter(|_| class != DialClass::Session)
        {
            Some(slots) => Some(slots.clone().acquire_owned().await),
            None => None,
        }
        .transpose()
        .map_err(|_| failure(ConnectFailureKind::Cancelled))?;
        let total = self
            .total
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| failure(ConnectFailureKind::Cancelled))?;
        Ok(DialPermit {
            _total: total,
            _auxiliary: auxiliary,
            _bulk: bulk,
        })
    }
}

struct State<T: ReusableChannel> {
    network: NonZeroU64,
    entries: HashMap<ChannelKey, Entry<T>>,
    #[cfg(feature = "onion")]
    network_fence: ConnectCancellation,
    #[cfg(feature = "onion")]
    optional_route: CarrierFence,
    #[cfg(feature = "onion")]
    dedicated: usize,
}

#[cfg(feature = "onion")]
pub(crate) struct DedicatedChannel<T: ReusableChannel> {
    manager: Arc<Manager<T>>,
    pub(crate) lifetime: crate::ChannelLiveness,
}

#[cfg(feature = "onion")]
impl<T: ReusableChannel> Drop for DedicatedChannel<T> {
    fn drop(&mut self) {
        self.manager.lock().dedicated -= 1;
    }
}

impl<T: ReusableChannel> State<T> {
    fn channel_count(&self) -> usize {
        let count = self.entries.len();
        #[cfg(feature = "onion")]
        let count = count + self.dedicated;
        count
    }
}

enum Entry<T: ReusableChannel> {
    Connecting(Arc<Flight<T>>),
    Ready(Arc<T>),
    Terminal(ConnectStage, ConnectFailureKind),
}

type Outcome<T> = Result<Arc<T>, Arc<ConnectFailure>>;

struct Flight<T: ReusableChannel> {
    outcome: watch::Sender<Option<Outcome<T>>>,
    waiters: AtomicUsize,
    cancel: ConnectCancellation,
}

impl<T: ReusableChannel> Flight<T> {
    fn new_waiter() -> Waiter<T> {
        let (outcome, _) = watch::channel(None);
        Waiter(Arc::new(Self {
            outcome,
            waiters: AtomicUsize::new(1),
            cancel: ConnectCancellation::new(),
        }))
    }

    fn join(self: &Arc<Self>) -> Result<Option<Waiter<T>>, ConnectFailure> {
        // Zero marks a departing flight even before its cancellation is signaled.
        match self
            .waiters
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count > 0 && count < MAX_WAITERS_PER_CHANNEL).then_some(count + 1)
            }) {
            Ok(_) => Ok(Some(Waiter(self.clone()))),
            Err(0) => Ok(None),
            Err(_) => Err(failure(ConnectFailureKind::Unavailable)),
        }
    }
}

struct Waiter<T: ReusableChannel>(Arc<Flight<T>>);

impl<T: ReusableChannel> Drop for Waiter<T> {
    fn drop(&mut self) {
        if self.0.waiters.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.cancel.cancel();
        }
    }
}

impl<T: ReusableChannel> Waiter<T> {
    async fn result(
        &self,
        deadline: Instant,
        cancel: &ConnectCancellation,
    ) -> Result<Arc<T>, ConnectFailure> {
        let mut outcome = self.0.outcome.subscribe();
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(failure(ConnectFailureKind::Cancelled)),
            value = tokio::time::timeout_at(deadline, outcome.wait_for(Option::is_some)) => {
                let result = value.map_err(|_| failure(ConnectFailureKind::Timeout))?
                    .map_err(|_| failure(ConnectFailureKind::Cancelled))?.clone();
                result.ok_or_else(|| failure(ConnectFailureKind::Cancelled))?
                    .map_err(|error| ConnectFailure::new(error.stage(), error.kind()))
            }
        }
    }
}

impl<T: ReusableChannel> Default for ChannelManager<T> {
    fn default() -> Self {
        Self::configured(NonZeroU64::MIN, ChannelLimits::default(), false)
    }
}

impl<T: ReusableChannel> ChannelManager<T> {
    pub fn new(generation: NonZeroU64, limits: ChannelLimits) -> Result<Self, ConnectFailure> {
        if limits.channels == 0
            || limits.parallel_dials == 0
            || limits.idle.is_zero()
            || limits.parallel_dials > limits.channels
            || limits.channels > 256
        {
            return Err(failure(ConnectFailureKind::Configuration));
        }
        Ok(Self::configured(generation, limits, false))
    }

    /// Keep one entry and one simultaneous handshake available for chat on
    /// the connector that also owns optional and dedicated Onion channels.
    #[cfg(feature = "onion")]
    #[must_use]
    pub fn reserving_session() -> Self {
        Self::configured(NonZeroU64::MIN, ChannelLimits::default(), true)
    }

    fn configured(generation: NonZeroU64, limits: ChannelLimits, reserve_session: bool) -> Self {
        Self(Arc::new(Manager {
            state: Mutex::new(State {
                network: generation,
                entries: HashMap::new(),
                #[cfg(feature = "onion")]
                network_fence: ConnectCancellation::new(),
                #[cfg(feature = "onion")]
                optional_route: CarrierFence::default(),
                #[cfg(feature = "onion")]
                dedicated: 0,
            }),
            slots: DialSlots {
                total: Arc::new(Semaphore::new(limits.parallel_dials)),
                auxiliary: (reserve_session && limits.parallel_dials > 1)
                    .then(|| Arc::new(Semaphore::new(limits.parallel_dials - 1))),
                bulk: (reserve_session && limits.parallel_dials > 2)
                    .then(|| Arc::new(Semaphore::new(limits.parallel_dials - 2))),
            },
            limits,
            jitter: AtomicUsize::new(0),
        }))
    }

    #[must_use]
    pub fn network_generation(&self) -> NonZeroU64 {
        self.0.lock().network
    }

    /// Capture the lifetime of the exact network used by an isolated dial.
    #[cfg(feature = "onion")]
    pub(crate) fn network_liveness(
        &self,
        generation: NonZeroU64,
    ) -> Option<crate::ChannelLiveness> {
        let state = self.0.lock();
        (state.network == generation)
            .then(|| crate::ChannelLiveness::new(state.network_fence.clone(), None))
    }

    /// Advance the generation before admitting work on a new network. The old
    /// I/O is retired even when existing callers hold references to it.
    pub fn advance_network(&self, generation: NonZeroU64) -> Result<(), ConnectFailure> {
        let entries = {
            let mut state = self.0.lock();
            if generation <= state.network {
                return Err(failure(ConnectFailureKind::Configuration));
            }
            state.network = generation;
            #[cfg(feature = "onion")]
            {
                std::mem::replace(&mut state.network_fence, ConnectCancellation::new()).cancel();
                std::mem::take(&mut state.optional_route).0.cancel();
            }
            std::mem::take(&mut state.entries)
        };
        for entry in entries.into_values() {
            entry.retire();
        }
        Ok(())
    }

    #[cfg(feature = "onion")]
    pub(crate) fn optional_route(&self) -> CarrierFence {
        self.0.lock().optional_route.clone()
    }

    /// Retire managed optional I/O after a platform route change. The Session
    /// socket and signed rollover control retain their own live route.
    #[cfg(feature = "onion")]
    pub fn retire_managed_optional_routes(&self) {
        let entries = {
            let mut state = self.0.lock();
            std::mem::take(&mut state.optional_route).0.cancel();
            state
                .entries
                .extract_if(|key, _| key.optional_route.is_some())
                .map(|(_, entry)| entry)
                .collect::<Vec<_>>()
        };
        for entry in entries {
            entry.retire();
        }
    }

    /// Own a key whose purpose cannot be owned by another concurrent caller.
    #[must_use]
    pub fn lease_unique(&self, key: ChannelKey) -> UniqueChannelLease<T> {
        UniqueChannelLease {
            manager: self.clone(),
            key,
        }
    }

    /// Retire the exact configured authorization scope. A new enrollment
    /// acquires under its new profile revision and independently checked pin.
    pub fn retire(&self, key: &ChannelKey) {
        let entry = self.0.lock().entries.remove(key);
        if let Some(entry) = entry {
            entry.retire();
        }
    }

    /// Cancel held sockets and remove ready or in-flight entries for exactly
    /// this route owner. Stale callers cannot reacquire through an old fence.
    #[cfg(feature = "onion")]
    pub(crate) fn retire_carrier(&self, carrier: &CarrierFence) {
        let entries = {
            let mut state = self.0.lock();
            carrier.0.cancel();
            let keys: Vec<_> = state
                .entries
                .keys()
                .filter(|key| key.carrier.as_ref() == Some(carrier))
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| state.entries.remove(&key))
                .collect::<Vec<_>>()
        };
        for entry in entries {
            entry.retire();
        }
    }

    #[cfg(feature = "onion")]
    pub(crate) async fn reserve_dedicated(
        &self,
        carrier: &CarrierFence,
        cancellation: &ConnectCancellation,
        deadline: Instant,
    ) -> Result<(DedicatedChannel<T>, DialPermit), ConnectFailure> {
        let (network, lifetime) = {
            let state = self.0.lock();
            (
                state.network,
                crate::ChannelLiveness::new(
                    state.optional_route.0.as_ref().clone(),
                    Some(carrier.0.as_ref().clone()),
                ),
            )
        };
        if cancellation.is_cancelled() || lifetime.is_retired() {
            return Err(failure(ConnectFailureKind::Cancelled));
        }
        if Instant::now() >= deadline {
            return Err(failure(ConnectFailureKind::Timeout));
        }
        let dial = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(failure(ConnectFailureKind::Cancelled)),
            () = lifetime.retired() => return Err(failure(ConnectFailureKind::Cancelled)),
            () = tokio::time::sleep_until(deadline) => return Err(failure(ConnectFailureKind::Timeout)),
            permit = self.0.slots.acquire(DialClass::Auxiliary) => permit?,
        };
        let mut state = self.0.lock();
        if state.network != network || lifetime.is_retired() {
            return Err(failure(ConnectFailureKind::Cancelled));
        }
        if !self.0.can_admit(&state, DialClass::Auxiliary) {
            return Err(failure(ConnectFailureKind::Unavailable));
        }
        state.dedicated += 1;
        Ok((
            DedicatedChannel {
                manager: self.0.clone(),
                lifetime,
            },
            dial,
        ))
    }

    /// Reuse a ready channel or start one bounded single-flight negotiation.
    /// `dial` establishes this exact route. It sends no application effects.
    pub async fn acquire<F, Fut>(
        &self,
        key: ChannelKey,
        deadline: Instant,
        cancellation: &ConnectCancellation,
        dial: F,
    ) -> Result<Arc<T>, ConnectFailure>
    where
        F: Fn(ConnectCancellation) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, ConnectFailure>> + Send + 'static,
    {
        let mut dial = Some(dial);
        let result = self
            .acquire_once(key.clone(), deadline, cancellation, &mut dial)
            .await;
        // A joined negotiation can run under an earlier caller's deadline.
        // Give this caller one acquisition under its own remaining budget.
        if dial.is_some()
            && deadline > Instant::now()
            && result
                .as_ref()
                .is_err_and(|error| error.kind() == ConnectFailureKind::Timeout)
        {
            return self
                .acquire_once(key, deadline, cancellation, &mut dial)
                .await;
        }
        result
    }

    async fn acquire_once<F, Fut>(
        &self,
        key: ChannelKey,
        deadline: Instant,
        cancellation: &ConnectCancellation,
        dial: &mut Option<F>,
    ) -> Result<Arc<T>, ConnectFailure>
    where
        F: Fn(ConnectCancellation) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, ConnectFailure>> + Send + 'static,
    {
        if cancellation.is_cancelled() {
            return Err(failure(ConnectFailureKind::Cancelled));
        }
        if deadline <= Instant::now() {
            return Err(failure(ConnectFailureKind::Timeout));
        }
        let (waiter, launch, previous) = {
            let mut state = self.0.lock();
            // A visit cancels before removing its cached key. Recheck under
            // this lock so that removal cannot race a late insertion.
            if cancellation.is_cancelled()
                || key.network_generation != state.network
                || key.retired()
            {
                return Err(failure(ConnectFailureKind::Cancelled));
            }
            if deadline <= Instant::now() {
                return Err(failure(ConnectFailureKind::Timeout));
            }
            match state.entries.get(&key) {
                Some(Entry::Ready(connection)) => match connection.ended() {
                    None => return Ok(connection.clone()),
                    Some(kind) if terminal(kind) => {
                        state
                            .entries
                            .insert(key, Entry::Terminal(ConnectStage::Upgrade, kind));
                        return Err(ConnectFailure::new(ConnectStage::Upgrade, kind));
                    }
                    Some(_) => {}
                },
                Some(Entry::Terminal(stage, kind)) => {
                    return Err(ConnectFailure::new(*stage, *kind));
                }
                _ => {}
            }
            let existing = match state.entries.get(&key) {
                Some(Entry::Connecting(flight)) if !flight.cancel.is_cancelled() => {
                    flight.join()?
                }
                _ => None,
            };
            if let Some(waiter) = existing {
                (waiter, false, None)
            } else {
                if !self.0.can_admit(&state, key.dial_class()) && !state.entries.contains_key(&key)
                {
                    return Err(failure(ConnectFailureKind::Unavailable));
                }
                let waiter = Flight::new_waiter();
                let previous = state
                    .entries
                    .insert(key.clone(), Entry::Connecting(waiter.0.clone()));
                (waiter, true, previous)
            }
        };
        if let Some(previous) = previous {
            previous.retire();
        }
        if launch {
            let dial = dial
                .take()
                .ok_or_else(|| failure(ConnectFailureKind::Cancelled))?;
            let manager = Arc::downgrade(&self.0);
            let slots = self.0.slots.clone();
            let flight = waiter.0.clone();
            let jitter = self.0.jitter.fetch_add(1, Ordering::Relaxed) % 191;
            let key = key.clone();
            tokio::spawn(async move {
                let attempt = recover(
                    slots,
                    key.dial_class(),
                    &flight.cancel,
                    deadline,
                    jitter,
                    dial,
                );
                let result = tokio::select! {
                    biased;
                    () = flight.cancel.cancelled() => Err(failure(ConnectFailureKind::Cancelled)),
                    () = tokio::time::sleep_until(deadline) => Err(failure(ConnectFailureKind::Timeout)),
                    result = attempt => result,
                };
                complete(manager, key, flight, result);
            });
        }
        let value = waiter.result(deadline, cancellation).await?;
        let state = self.0.lock();
        if cancellation.is_cancelled()
            || state.network != key.network_generation
            || key.retired()
            || !matches!(state.entries.get(&key), Some(Entry::Ready(current)) if Arc::ptr_eq(current, &value))
        {
            return Err(failure(ConnectFailureKind::Cancelled));
        }
        if deadline <= Instant::now() {
            return Err(failure(ConnectFailureKind::Timeout));
        }
        Ok(value)
    }
}

impl<T: ReusableChannel> Manager<T> {
    fn can_admit(&self, state: &State<T>, class: DialClass) -> bool {
        let occupied = state.channel_count();
        if occupied >= self.limits.channels {
            return false;
        }
        if class == DialClass::Session || self.slots.auxiliary.is_none() {
            return true;
        }
        let active = |class| {
            state.entries.iter().any(|(key, entry)| {
                key.dial_class() == class && !matches!(entry, Entry::Terminal(..))
            })
        };
        let reserved = usize::from(!active(DialClass::Session))
            + usize::from(
                class == DialClass::Auxiliary
                    && self.slots.bulk.is_some()
                    && !active(DialClass::Decision),
            );
        occupied + reserved < self.limits.channels
    }

    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl<T: ReusableChannel> Drop for Manager<T> {
    fn drop(&mut self) {
        let state = self
            .state
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for entry in std::mem::take(&mut state.entries).into_values() {
            entry.retire();
        }
    }
}

impl<T: ReusableChannel> Entry<T> {
    fn retire(self) {
        match self {
            Self::Ready(connection) => connection.retire(),
            Self::Connecting(flight) => flight.cancel.cancel(),
            Self::Terminal(..) => {}
        }
    }
}

async fn recover<T, F, Fut>(
    slots: DialSlots,
    class: DialClass,
    cancellation: &ConnectCancellation,
    deadline: Instant,
    jitter: usize,
    dial: F,
) -> Result<T, ConnectFailure>
where
    F: Fn(ConnectCancellation) -> Fut,
    Fut: Future<Output = Result<T, ConnectFailure>>,
{
    let mut remaining = MAX_RECOVERY_ATTEMPTS;
    loop {
        let result = {
            let _slot = slots.acquire(class).await?;
            if cancellation.is_cancelled() {
                return Err(failure(ConnectFailureKind::Cancelled));
            }
            if Instant::now() >= deadline {
                return Err(failure(ConnectFailureKind::Timeout));
            }
            dial(cancellation.clone()).await
        };
        remaining -= 1;
        match result {
            Err(error) if remaining > 0 && error.is_retryable() => {
                tokio::time::sleep(Duration::from_millis(80 + jitter as u64)).await
            }
            result => return result,
        }
    }
}

fn complete<T: ReusableChannel>(
    manager: Weak<Manager<T>>,
    key: ChannelKey,
    flight: Arc<Flight<T>>,
    result: Result<T, ConnectFailure>,
) {
    let outcome = result.map(Arc::new).map_err(Arc::new);
    if let Some(owner) = manager.upgrade() {
        let mut state = owner.lock();
        let current = state.network == key.network_generation
            && !key.retired()
            && !flight.cancel.is_cancelled()
            && flight.waiters.load(Ordering::Acquire) > 0
            && matches!(state.entries.get(&key), Some(Entry::Connecting(current)) if Arc::ptr_eq(current, &flight));
        if current {
            match &outcome {
                Ok(connection) => {
                    state
                        .entries
                        .insert(key.clone(), Entry::Ready(connection.clone()));
                    let idle = owner.limits.idle;
                    tokio::spawn(expire_idle(manager, key, Arc::downgrade(connection), idle));
                }
                Err(error) if terminal(error.kind()) => {
                    state
                        .entries
                        .insert(key, Entry::Terminal(error.stage(), error.kind()));
                }
                Err(_) => {
                    state.entries.remove(&key);
                }
            }
            drop(state);
            flight.outcome.send_replace(Some(outcome));
            return;
        }
        if matches!(state.entries.get(&key), Some(Entry::Connecting(current)) if Arc::ptr_eq(current, &flight))
        {
            state.entries.remove(&key);
        }
    }
    if let Ok(connection) = outcome {
        connection.retire();
    }
    flight
        .outcome
        .send_replace(Some(Err(Arc::new(failure(ConnectFailureKind::Cancelled)))));
}

async fn expire_idle<T: ReusableChannel>(
    manager: Weak<Manager<T>>,
    key: ChannelKey,
    channel: Weak<T>,
    idle: Duration,
) {
    let mut unleased_since = None;
    loop {
        tokio::time::sleep(idle.min(Duration::from_secs(5))).await;
        let Some(manager) = manager.upgrade() else {
            return;
        };
        let mut state = manager.lock();
        let Some(Entry::Ready(connection)) = state.entries.get(&key) else {
            return;
        };
        if !Weak::ptr_eq(&Arc::downgrade(connection), &channel) {
            return;
        }
        if let Some(kind) = connection.ended() {
            if terminal(kind) {
                state
                    .entries
                    .insert(key, Entry::Terminal(ConnectStage::Upgrade, kind));
            } else {
                state.entries.remove(&key);
            }
            return;
        }
        if Arc::strong_count(connection) > 1 {
            unleased_since = None;
            continue;
        }
        let now = Instant::now();
        let since = *unleased_since.get_or_insert(now);
        if now.duration_since(since) >= idle {
            let entry = state.entries.remove(&key);
            drop(state);
            if let Some(entry) = entry {
                entry.retire();
            }
            return;
        }
    }
}

fn terminal(kind: ConnectFailureKind) -> bool {
    !matches!(
        kind,
        ConnectFailureKind::Timeout
            | ConnectFailureKind::Unavailable
            | ConnectFailureKind::Cancelled
    )
}

fn failure(kind: ConnectFailureKind) -> ConnectFailure {
    ConnectFailure::new(ConnectStage::Configuration, kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Notify;

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    #[derive(Debug, Default)]
    struct TestConnection(AtomicBool);

    impl ReusableChannel for TestConnection {
        fn ended(&self) -> Option<ConnectFailureKind> {
            self.0
                .load(Ordering::Acquire)
                .then_some(ConnectFailureKind::Unavailable)
        }

        fn retire(&self) {
            self.0.store(true, Ordering::Release);
        }
    }

    fn key(
        channel: ClientChannel,
        generation: NonZeroU64,
    ) -> Result<ChannelKey, Box<dyn std::error::Error + Send + Sync>> {
        let mut key = ChannelKey::client(
            [1; 32],
            NodeId::try_from_str("peer")?,
            [2; 32],
            "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".parse()?,
            ClientChannel::Session,
            ClientChannelScope {
                profile_revision: NonZeroU64::MIN,
                locator_generation: LocatorGeneration::FIRST,
                network_generation: generation,
                purpose: b"fixture-principal",
            },
            &ConnectOptions::new("fixture"),
        )?;
        // Exercise isolation between cache families without granting a route.
        key.family = ChannelFamily::Client(channel);
        Ok(key)
    }

    #[cfg(feature = "onion")]
    #[test]
    fn platform_handover_changes_only_the_network_of_a_pinned_domain() -> TestResult {
        let manager = ChannelManager::<TestConnection>::default();
        let other = ChannelManager::<TestConnection>::default();
        let first = manager.network_generation();
        let next = first.checked_add(1).ok_or("network generation overflow")?;
        let channel = ClientChannel::SessionQuery;
        let old = key(channel, first)?;
        let new = key(channel, next)?;
        let mut lease = manager.lease_unique(old.clone());
        assert!(
            lease
                .retain_pinned_network(&manager, channel, &new)
                .is_err()
        );
        manager.advance_network(next)?;
        other.advance_network(next)?;
        assert!(lease.retain_pinned_network(&other, channel, &new).is_err());
        let mut foreign = new.clone();
        foreign.peer_key = [3; 32];
        assert!(
            lease
                .retain_pinned_network(&manager, channel, &foreign)
                .is_err()
        );
        assert!(
            lease
                .retain_pinned_network(&manager, ClientChannel::Attachments, &new)
                .is_err()
        );
        assert!(
            lease
                .retain_pinned_network(&manager, channel, &old)
                .is_err()
        );
        assert_eq!(lease.key(), &old);
        lease.retain_pinned_network(&manager, channel, &new)?;
        assert_eq!(lease.key(), &new);
        Ok(())
    }

    #[tokio::test]
    async fn domains_reuse_exact_options_and_isolate_limits_and_methods() -> TestResult {
        let network = NonZeroU64::MIN;
        let server = NodeId::try_from_str("gateway")?;
        let locator: OnionLocator =
            "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".parse()?;
        let make = |channel, options: &ConnectOptions| {
            ChannelKey::client(
                [1; 32],
                server.clone(),
                [2; 32],
                locator.clone(),
                channel,
                ClientChannelScope {
                    profile_revision: network,
                    locator_generation: LocatorGeneration::FIRST,
                    network_generation: network,
                    purpose: b"one-subscription",
                },
                options,
            )
        };
        let manager = ChannelManager::<TestConnection>::default();
        let deadline = Instant::now() + Duration::from_secs(3);
        let cancel = ConnectCancellation::new();
        let mut keys = std::collections::HashSet::new();
        for channel in harw_protocol::channel::CLIENT_DOMAINS {
            let mut options = ConnectOptions::new("one-socket");
            let original = make(channel, &options)?;
            assert!(keys.insert(original.clone()));
            let first = manager
                .acquire(original.clone(), deadline, &cancel, |_| async {
                    Ok(TestConnection::default())
                })
                .await?;
            let second = manager
                .acquire(original.clone(), deadline, &cancel, |_| async {
                    Err(failure(ConnectFailureKind::UnsupportedRoute))
                })
                .await?;
            assert!(Arc::ptr_eq(&first, &second));
            options.limits.response_buffer += 1;
            assert_ne!(original, make(channel, &options)?);
            options.limits.response_buffer -= 1;
            options.features.push("x".repeat(1024));
            assert_ne!(original, make(channel, &options)?);
            manager.retire(&original);
            assert!(first.ended().is_some());
        }
        Ok(())
    }

    #[tokio::test]
    async fn auxiliary_capacity_cannot_take_the_reserved_session_entry() -> TestResult {
        let network = NonZeroU64::MIN;
        let manager = ChannelManager::<TestConnection>::configured(
            network,
            ChannelLimits {
                channels: 2,
                parallel_dials: 2,
                ..ChannelLimits::default()
            },
            true,
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        let cancellation = ConnectCancellation::new();
        let files = manager
            .acquire(
                key(ClientChannel::Files, network)?,
                deadline,
                &cancellation,
                |_| std::future::ready(Ok(TestConnection::default())),
            )
            .await?;
        let dod = manager
            .acquire(
                key(ClientChannel::Dod, network)?,
                deadline,
                &cancellation,
                |_| std::future::ready(Ok(TestConnection::default())),
            )
            .await;
        assert!(matches!(dod, Err(error) if error.kind() == ConnectFailureKind::Unavailable));
        #[cfg(feature = "onion")]
        {
            let carrier = CarrierFence::default();
            let dedicated = manager
                .reserve_dedicated(&carrier, &cancellation, deadline)
                .await;
            assert!(
                matches!(dedicated, Err(error) if error.kind() == ConnectFailureKind::Unavailable)
            );
        }
        let session = manager
            .acquire(
                key(ClientChannel::Session, network)?,
                deadline,
                &cancellation,
                |_| std::future::ready(Ok(TestConnection::default())),
            )
            .await?;
        assert!(session.ended().is_none());
        assert!(files.ended().is_none());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn bulk_pressure_preserves_a_decision_and_a_chat_dial_and_entry() -> TestResult {
        let network = NonZeroU64::MIN;
        let manager = ChannelManager::<TestConnection>::configured(
            network,
            ChannelLimits {
                channels: 3,
                parallel_dials: 3,
                ..ChannelLimits::default()
            },
            true,
        );
        {
            let slots = &manager.0.slots;
            let _bulk = slots.acquire(DialClass::Auxiliary).await?;
            let limit = Duration::from_millis(1);
            assert!(
                tokio::time::timeout(limit, slots.acquire(DialClass::Auxiliary))
                    .await
                    .is_err()
            );
            let _decision =
                tokio::time::timeout(limit, slots.acquire(DialClass::Decision)).await??;
            assert!(
                tokio::time::timeout(limit, slots.acquire(DialClass::Decision))
                    .await
                    .is_err()
            );
            let _session = tokio::time::timeout(limit, slots.acquire(DialClass::Session)).await??;
            assert_eq!(slots.total.available_permits(), 0);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let cancel = ConnectCancellation::new();
        let dial = |_| std::future::ready(Ok(TestConnection::default()));
        let files = manager
            .acquire(key(ClientChannel::Files, network)?, deadline, &cancel, dial)
            .await?;
        let extra = manager
            .acquire(
                key(ClientChannel::SessionQuery, network)?,
                deadline,
                &cancel,
                dial,
            )
            .await;
        assert!(matches!(extra, Err(error) if error.kind() == ConnectFailureKind::Unavailable));
        let action = manager
            .acquire(
                key(ClientChannel::DodAction, network)?,
                deadline,
                &cancel,
                dial,
            )
            .await?;
        let session = manager
            .acquire(
                key(ClientChannel::Session, network)?,
                deadline,
                &cancel,
                dial,
            )
            .await?;
        assert!(files.ended().is_none() && action.ended().is_none() && session.ended().is_none());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_wins_a_simultaneous_deadline_before_the_dial() -> TestResult {
        let manager = ChannelManager::<TestConnection>::default();
        for cancelled in [false, true] {
            let cancel = ConnectCancellation::new();
            if cancelled {
                cancel.cancel();
            }
            let result = recover(
                manager.0.slots.clone(),
                DialClass::Auxiliary,
                &cancel,
                Instant::now(),
                0,
                |_| std::future::ready(Ok(TestConnection::default())),
            )
            .await;
            assert_eq!(
                result.unwrap_err().kind(),
                if cancelled {
                    ConnectFailureKind::Cancelled
                } else {
                    ConnectFailureKind::Timeout
                }
            );
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn session_handshake_has_capacity_while_an_auxiliary_handshake_is_pending() -> TestResult
    {
        let network = NonZeroU64::MIN;
        let manager = ChannelManager::<TestConnection>::configured(
            network,
            ChannelLimits {
                channels: 3,
                parallel_dials: 2,
                ..ChannelLimits::default()
            },
            true,
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        let cancellation = ConnectCancellation::new();
        let file_dialing = Arc::new(Notify::new());
        let release_files = Arc::new(Notify::new());
        let session_online = Arc::new(AtomicBool::new(false));
        let dod_saw_session = Arc::new(AtomicBool::new(false));
        let files = key(ClientChannel::Files, network)?;
        let dod = key(ClientChannel::Dod, network)?;
        let session = key(ClientChannel::Session, network)?;
        let (files_result, (dod_result, session_result)) = tokio::join!(
            manager.acquire(files, deadline, &cancellation, {
                let file_dialing = file_dialing.clone();
                let release_files = release_files.clone();
                move |_| {
                    let release_files = release_files.clone();
                    file_dialing.notify_one();
                    async move {
                        release_files.notified().await;
                        Ok(TestConnection::default())
                    }
                }
            }),
            async {
                file_dialing.notified().await;
                tokio::join!(
                    manager.acquire(dod, deadline, &cancellation, {
                        let dod_saw_session = dod_saw_session.clone();
                        let session_online = session_online.clone();
                        move |_| {
                            dod_saw_session
                                .store(session_online.load(Ordering::Acquire), Ordering::Release);
                            std::future::ready(Ok(TestConnection::default()))
                        }
                    }),
                    async {
                        tokio::task::yield_now().await;
                        let result = manager
                            .acquire(session, deadline, &cancellation, |_| {
                                std::future::ready(Ok(TestConnection::default()))
                            })
                            .await;
                        session_online.store(result.is_ok(), Ordering::Release);
                        release_files.notify_one();
                        result
                    }
                )
            }
        );
        assert!(files_result?.ended().is_none());
        assert!(session_result?.ended().is_none());
        assert!(dod_result?.ended().is_none());
        assert!(dod_saw_session.load(Ordering::Acquire));
        Ok(())
    }

    #[cfg(feature = "onion")]
    #[tokio::test]
    async fn managed_dedicated_capacity_and_retirement_leave_the_sibling_live() -> TestResult {
        let manager = ChannelManager::<TestConnection>::new(
            NonZeroU64::MIN,
            ChannelLimits {
                channels: 2,
                parallel_dials: 1,
                ..ChannelLimits::default()
            },
        )?;
        let original = manager.network_generation();
        let old_scope = CarrierFence::default();
        let sibling_scope = CarrierFence::default();
        let replacement_scope = CarrierFence::default();
        let cancellation = ConnectCancellation::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        let (old, permit) = manager
            .reserve_dedicated(&old_scope, &cancellation, deadline)
            .await?;
        drop(permit);
        let (sibling, permit) = manager
            .reserve_dedicated(&sibling_scope, &cancellation, deadline)
            .await?;
        drop(permit);

        assert!(matches!(
            manager.reserve_dedicated(&replacement_scope, &cancellation, deadline).await,
            Err(error) if error.kind() == ConnectFailureKind::Unavailable
        ));
        manager.retire_carrier(&old_scope);
        assert!(old.lifetime.is_retired());
        assert!(!sibling.lifetime.is_retired());
        assert_eq!(manager.network_generation(), original);
        assert!(matches!(
            manager.reserve_dedicated(&replacement_scope, &cancellation, deadline).await,
            Err(error) if error.kind() == ConnectFailureKind::Unavailable
        ));
        drop(old);
        let (replacement, permit) = manager
            .reserve_dedicated(&replacement_scope, &cancellation, deadline)
            .await?;
        assert!(!replacement.lifetime.is_retired());

        let cancel_waiter = ConnectCancellation::new();
        let result = tokio::join!(
            manager.reserve_dedicated(&sibling_scope, &cancel_waiter, deadline),
            async {
                cancel_waiter.cancel();
            }
        )
        .0;
        assert!(matches!(result, Err(error) if error.kind() == ConnectFailureKind::Cancelled));
        assert!(matches!(
            manager.reserve_dedicated(&sibling_scope, &cancellation, Instant::now()).await,
            Err(error) if error.kind() == ConnectFailureKind::Timeout
        ));
        drop(permit);
        manager.advance_network(original.checked_add(1).ok_or("network fixture")?)?;
        assert!(replacement.lifetime.is_retired());
        assert!(sibling.lifetime.is_retired());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn retry_backoff_leaves_a_dial_slot_available_to_other_channels() -> TestResult {
        let manager = ChannelManager::<TestConnection>::new(
            NonZeroU64::MIN,
            ChannelLimits {
                channels: 2,
                parallel_dials: 1,
                ..ChannelLimits::default()
            },
        )?;
        let generation = manager.network_generation();
        let files = key(ClientChannel::Files, generation)?;
        let session = key(ClientChannel::Session, generation)?;
        let cancellation = ConnectCancellation::new();
        let failed = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let files_dial = {
            let failed = failed.clone();
            let calls = calls.clone();
            move |_| {
                let result = if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    failed.notify_one();
                    Err(failure(ConnectFailureKind::Unavailable))
                } else {
                    Ok(TestConnection::default())
                };
                std::future::ready(result)
            }
        };
        let (files_result, session_result) = tokio::join!(
            manager.acquire(
                files,
                Instant::now() + Duration::from_secs(3),
                &cancellation,
                files_dial,
            ),
            async {
                failed.notified().await;
                manager
                    .acquire(
                        session,
                        Instant::now() + Duration::from_millis(40),
                        &cancellation,
                        |_| std::future::ready(Ok(TestConnection::default())),
                    )
                    .await
            }
        );
        assert!(session_result?.ended().is_none());
        assert!(files_result?.ended().is_none());
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn new_caller_replaces_flight_when_its_last_waiter_has_departed() -> TestResult {
        let manager = ChannelManager::<TestConnection>::default();
        let scope = key(ClientChannel::Session, manager.network_generation())?;
        let (outcome, _) = watch::channel(None);
        // The last waiter dropped its reference count and has yet to signal cancellation.
        let flight = Arc::new(Flight {
            outcome,
            waiters: AtomicUsize::new(0),
            cancel: ConnectCancellation::new(),
        });
        manager
            .0
            .lock()
            .entries
            .insert(scope.clone(), Entry::Connecting(flight.clone()));
        let connection = manager
            .acquire(
                scope,
                Instant::now() + Duration::from_secs(3),
                &ConnectCancellation::new(),
                |_| std::future::ready(Ok(TestConnection::default())),
            )
            .await?;
        assert!(connection.ended().is_none());
        assert!(flight.cancel.is_cancelled());
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_callers_share_only_the_same_channel_family() -> TestResult {
        let manager = ChannelManager::default();
        let key = |family| key(family, manager.network_generation());
        let file = key(ClientChannel::Files)?;
        let dod = key(ClientChannel::Dod)?;
        let calls = Arc::new(AtomicUsize::new(0));
        let ready = Arc::new(Notify::new());
        let dial = {
            let calls = calls.clone();
            let ready = ready.clone();
            move |_| {
                let calls = calls.clone();
                let ready = ready.clone();
                async move {
                    calls.fetch_add(1, Ordering::AcqRel);
                    ready.notified().await;
                    Ok(TestConnection::default())
                }
            }
        };
        let cancel = ConnectCancellation::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        let (one, two, ()) = tokio::join!(
            manager.acquire(file.clone(), deadline, &cancel, dial.clone()),
            manager.acquire(file, deadline, &cancel, dial),
            async {
                tokio::task::yield_now().await;
                ready.notify_one();
            },
        );
        let (one, two) = (one?, two?);
        assert!(Arc::ptr_eq(&one, &two));
        assert_eq!(calls.load(Ordering::Acquire), 1);
        let other = manager
            .acquire(dod, deadline, &cancel, |_| {
                std::future::ready(Ok(TestConnection::default()))
            })
            .await?;
        assert!(!Arc::ptr_eq(&one, &other));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_joined_timeout_leaves_the_later_caller_its_own_dial_budget() -> TestResult {
        let manager = ChannelManager::<TestConnection>::default();
        let key = key(ClientChannel::Session, manager.network_generation())?;
        let first = ConnectCancellation::new();
        let second = ConnectCancellation::new();
        let started = Arc::new(Notify::new());
        let later_dialed = Arc::new(AtomicUsize::new(0));
        let now = Instant::now();
        let (first_result, second_result) = tokio::join!(
            manager.acquire(key.clone(), now + Duration::from_millis(20), &first, {
                let started = started.clone();
                move |_| {
                    started.notify_one();
                    std::future::pending::<Result<TestConnection, ConnectFailure>>()
                }
            }),
            async {
                started.notified().await;
                manager
                    .acquire(key, now + Duration::from_secs(1), &second, {
                        let later_dialed = later_dialed.clone();
                        move |_| {
                            later_dialed.fetch_add(1, Ordering::Relaxed);
                            std::future::ready(Ok(TestConnection::default()))
                        }
                    })
                    .await
            },
        );
        assert!(matches!(first_result, Err(error) if error.kind() == ConnectFailureKind::Timeout));
        assert!(second_result?.ended().is_none());
        assert_eq!(later_dialed.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[tokio::test]
    async fn generation_change_cancels_a_late_handshake_and_retires_held_connections() -> TestResult
    {
        let manager = ChannelManager::default();
        let generation = manager.network_generation();
        let deadline = Instant::now() + Duration::from_secs(3);
        let cancel = ConnectCancellation::new();
        let files = key(ClientChannel::Files, generation)?;
        let held = manager
            .acquire(files.clone(), deadline, &cancel, |_| {
                std::future::ready(Ok(TestConnection::default()))
            })
            .await?;
        let dod = key(ClientChannel::Dod, generation)?;
        let changed = generation
            .checked_add(1)
            .ok_or("test generation exhausted")?;
        let started = Arc::new(Notify::new());
        let acquiring = manager.acquire(dod, deadline, &cancel, {
            let started = started.clone();
            move |_| {
                started.notify_one();
                std::future::pending()
            }
        });
        let (result, change) = tokio::join!(acquiring, async {
            started.notified().await;
            manager.advance_network(changed)
        });
        change?;
        assert_eq!(result.unwrap_err().kind(), ConnectFailureKind::Cancelled);
        assert!(held.0.load(Ordering::Acquire));
        let refused = manager
            .acquire(files, deadline, &cancel, |_| async {
                panic!("a retired network must not start a new physical channel")
            })
            .await;
        assert_eq!(refused.unwrap_err().kind(), ConnectFailureKind::Cancelled);
        let next = manager
            .acquire(
                key(ClientChannel::Files, changed)?,
                deadline,
                &cancel,
                |_| std::future::ready(Ok(TestConnection::default())),
            )
            .await?;
        assert!(!Arc::ptr_eq(&held, &next));
        Ok(())
    }

    #[tokio::test]
    async fn unique_scope_drop_reclaims_failed_negotiations_without_releasing_another_key()
    -> TestResult {
        let manager = ChannelManager::<TestConnection>::new(
            NonZeroU64::MIN,
            ChannelLimits {
                channels: 2,
                parallel_dials: 1,
                ..ChannelLimits::default()
            },
        )?;
        let generation = manager.network_generation();
        let lease = manager.lease_unique(key(ClientChannel::Dod, generation)?);
        let files = key(ClientChannel::Files, generation)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        let cancel = ConnectCancellation::new();
        let deny = |_| async {
            Err(ConnectFailure::new(
                ConnectStage::Upgrade,
                ConnectFailureKind::AuthorityDenied,
            ))
        };

        for channel in [lease.key().clone(), files.clone()] {
            let result = manager.acquire(channel, deadline, &cancel, deny).await;
            assert_eq!(
                result.unwrap_err().kind(),
                ConnectFailureKind::AuthorityDenied
            );
        }
        drop(lease);
        let session = key(ClientChannel::Session, generation)?;
        assert!(
            manager
                .acquire(session, deadline, &cancel, |_| async {
                    Ok(TestConnection::default())
                })
                .await
                .is_ok()
        );
        let retained = manager
            .acquire(files, deadline, &cancel, |_| async {
                panic!("a different terminal scope must survive this scope's drop")
            })
            .await;
        assert_eq!(
            retained.unwrap_err().kind(),
            ConnectFailureKind::AuthorityDenied
        );
        Ok(())
    }

    #[tokio::test]
    async fn terminal_pin_mismatch_does_not_retry_for_the_same_immutable_scope() -> TestResult {
        let manager = ChannelManager::<TestConnection>::default();
        let files = key(ClientChannel::Files, manager.network_generation())?;
        let deadline = Instant::now() + Duration::from_secs(3);
        let cancel = ConnectCancellation::new();
        let first = manager
            .acquire(files.clone(), deadline, &cancel, |_| {
                std::future::ready(Err(ConnectFailure::new(
                    ConnectStage::Trust,
                    ConnectFailureKind::PinMismatch,
                )))
            })
            .await;
        assert_eq!(first.unwrap_err().kind(), ConnectFailureKind::PinMismatch);
        let again = manager
            .acquire(files, deadline, &cancel, |_| async {
                panic!("pin denial must not be retried under the obsolete scope")
            })
            .await;
        assert_eq!(again.unwrap_err().kind(), ConnectFailureKind::PinMismatch);
        Ok(())
    }

    #[cfg(feature = "onion")]
    #[tokio::test]
    async fn rollover_retires_held_and_late_channels_only_for_its_exact_carrier() -> TestResult {
        let manager = ChannelManager::default();
        let network = manager.network_generation();
        let deadline = Instant::now() + Duration::from_secs(60);
        let cancelled = ConnectCancellation::new();
        let carrier = CarrierFence::default();
        let sibling = CarrierFence::default();
        let session = key(ClientChannel::Session, network)?.for_carrier(carrier.clone());
        let sibling_session = key(ClientChannel::Session, network)?.for_carrier(sibling);

        let open = |_| async { Ok(TestConnection::default()) };
        let ready = manager
            .acquire(session.clone(), deadline, &cancelled, open)
            .await?;
        let untouched = manager
            .acquire(sibling_session.clone(), deadline, &cancelled, open)
            .await?;
        let files = key(ClientChannel::Files, network)?.for_carrier(carrier.clone());
        let started = Arc::new(tokio::sync::Notify::new());
        let in_flight = {
            let manager = manager.clone();
            let started = Arc::clone(&started);
            let cancelled = cancelled.clone();
            tokio::spawn(async move {
                manager
                    .acquire(files, deadline, &cancelled, move |_| {
                        let started = Arc::clone(&started);
                        async move {
                            started.notify_one();
                            std::future::pending::<Result<TestConnection, ConnectFailure>>().await
                        }
                    })
                    .await
            })
        };
        started.notified().await;
        manager.retire_carrier(&carrier);
        assert_eq!(ready.ended(), Some(ConnectFailureKind::Unavailable));
        assert!(carrier.liveness().is_retired());
        assert!(
            matches!(in_flight.await?, Err(error) if error.kind() == ConnectFailureKind::Cancelled)
        );
        assert!(matches!(
            manager.acquire(session, deadline, &cancelled, open).await,
            Err(error) if error.kind() == ConnectFailureKind::Cancelled
        ));
        let again = manager
            .acquire(sibling_session, deadline, &cancelled, open)
            .await?;
        assert!(Arc::ptr_eq(&untouched, &again));
        assert!(untouched.ended().is_none());
        assert_eq!(manager.network_generation(), network);
        Ok(())
    }

    #[cfg(feature = "onion")]
    #[tokio::test]
    async fn platform_change_retires_managed_optional_io_and_keeps_chat() -> TestResult {
        let manager = ChannelManager::<TestConnection>::default();
        let network = manager.network_generation();
        let deadline = Instant::now() + Duration::from_secs(3);
        let cancellation = ConnectCancellation::new();
        let carrier = CarrierFence::default();
        let before = manager.optional_route();
        let chat = key(ClientChannel::Session, network)?.for_carrier(carrier.clone());
        let files = key(ClientChannel::Files, network)?.for_carrier(carrier.clone());
        let old_files = files.clone().with_optional_route(before.clone());
        let dod = key(ClientChannel::Dod, network)?
            .for_carrier(carrier.clone())
            .with_optional_route(before);
        let open = |_| async { Ok(TestConnection::default()) };
        let primary = manager
            .acquire(chat.clone(), deadline, &cancellation, open)
            .await?;
        let held = manager
            .acquire(old_files.clone(), deadline, &cancellation, open)
            .await?;
        let lifetime = old_files.managed_liveness(&carrier);
        let started = Arc::new(Notify::new());

        let acquiring = manager.acquire(dod, deadline, &cancellation, {
            let started = Arc::clone(&started);
            move |_| {
                started.notify_one();
                std::future::pending()
            }
        });
        let (pending, changed) = tokio::join!(acquiring, async {
            tokio::time::timeout_at(deadline, started.notified()).await?;
            manager.retire_managed_optional_routes();
            Ok::<_, tokio::time::error::Elapsed>(())
        });
        changed?;
        assert_eq!(pending.unwrap_err().kind(), ConnectFailureKind::Cancelled);
        assert!(lifetime.is_retired());
        assert!(held.ended().is_some());
        assert!(!carrier.liveness().is_retired());
        assert_eq!(manager.network_generation(), network);
        assert!(
            manager
                .network_liveness(network)
                .is_some_and(|route| !route.is_retired())
        );

        let same_chat = manager
            .acquire(chat, deadline, &cancellation, |_| async {
                panic!("a platform switch must leave primary Chat alive")
            })
            .await?;
        assert!(Arc::ptr_eq(&primary, &same_chat));
        let refused = manager
            .acquire(old_files, deadline, &cancellation, |_| async {
                panic!("the retired optional generation must not dial again")
            })
            .await;
        assert_eq!(refused.unwrap_err().kind(), ConnectFailureKind::Cancelled);
        let fresh = files.with_optional_route(manager.optional_route());
        let fresh_lifetime = fresh.managed_liveness(&carrier);
        let next = manager
            .acquire(fresh, deadline, &cancellation, open)
            .await?;
        assert!(!Arc::ptr_eq(&held, &next));
        assert!(!fresh_lifetime.is_retired());
        manager.retire_carrier(&carrier);
        assert!(fresh_lifetime.is_retired());
        assert!(primary.ended().is_some());
        Ok(())
    }
}
