//! Supervision of a signed address change beside the running publication. A
//! peer counts as ready only after it stored the exact offer and reached the
//! exact candidate launch itself. Unknown never counts as ready.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use harw_cloud_gateway::fleet::{
    FleetError, FleetTrust, Membership, PeerBinding, ProtectedFleetOwnerClient, Role,
};
use harw_node_transport::NodeIdentity;
use harw_onion::{
    OnionError, OnionLocator, OnionPublication, ProtectedPublisherStatus,
    rotation::LocatorGeneration,
};
use harw_protocol::onion_rollover::{Digest, HubAddressReply, HubAddressRequest, SignedOffer};
use harw_session_remote::rollover::RolloverError;
use tokio::{
    sync::{Notify, watch},
    task::JoinSet,
};

use super::{Error, Launcher, Live, MobileFleetHubPhase, Result, Run};
use crate::fleet_hub_publisher::{
    AndroidFleetPublisherError,
    rotation::{Address, now_ms},
    stored_pin,
};

/// How long the replaced address keeps serving after a change.
const DRAIN: Duration = Duration::from_secs(10 * 60);
const ROUND: Duration = Duration::from_secs(5);
const LAUNCH_RETRY: Duration = Duration::from_secs(30);
const PEER_RETRY: Duration = Duration::from_secs(15);
const PEER_RETRY_MAX: Duration = Duration::from_secs(5 * 60);
/// A ready peer proves its reach again at this interval.
const PEER_REFRESH: Duration = Duration::from_secs(2 * 60);
const STORE_ATTEMPTS: u32 = 3;
const STORE_WAIT: Duration = Duration::from_millis(50);

type Step = std::result::Result<Option<(LocatorGeneration, OnionLocator)>, RolloverError>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, uniffi::Enum)]
pub enum MobileFleetHubAddressPhase {
    Current,
    Preparing,
    Ready,
    Committed,
    Draining,
}

/// The signed address of this Hub. A peer count of `None` is not known yet,
/// which is different from zero.
#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct MobileFleetHubAddress {
    pub generation: u64,
    pub phase: MobileFleetHubAddressPhase,
    #[uniffi(default = None)]
    pub ready_peers: Option<u32>,
    #[uniffi(default = None)]
    pub required_peers: Option<u32>,
    #[uniffi(default = None)]
    pub candidate_generation: Option<u64>,
    #[uniffi(default = None)]
    pub change_id: Option<String>,
    #[uniffi(default = None)]
    pub expires_at_ms: Option<u64>,
    #[uniffi(default = None)]
    pub drain_until_ms: Option<u64>,
}

/// One publication of the candidate, as the peers must have reached it.
#[derive(Clone)]
struct Candidate {
    generation: LocatorGeneration,
    publication: OnionPublication,
    health: watch::Receiver<ProtectedPublisherStatus>,
}

impl Candidate {
    fn published(&self) -> bool {
        self.publication.is_live()
            && *self.health.borrow() == ProtectedPublisherStatus::DescriptorPublished
    }
}

/// The last answer of one peer, with the candidate launch it was asked about.
struct Report {
    reply: HubAddressReply,
    launch: Option<OnionPublication>,
}

#[derive(Default)]
struct Progress {
    running: Option<LocatorGeneration>,
    candidate: Option<Candidate>,
    /// `None` until the membership list was actually read.
    required: Option<BTreeSet<PeerBinding>>,
    reports: BTreeMap<PeerBinding, Report>,
    shown: Option<MobileFleetHubAddress>,
}

/// The address chain of the running role and what its peers answered.
pub(in crate::fleet_hub_publisher) struct Change {
    book: Mutex<Option<Arc<Address>>>,
    progress: Mutex<Progress>,
    wake: Notify,
}

impl Change {
    pub(super) fn new(book: Address) -> Arc<Self> {
        Arc::new(Self {
            book: Mutex::new(Some(Arc::new(book))),
            progress: Mutex::new(Progress::default()),
            wake: Notify::new(),
        })
    }

    pub(super) fn book(&self) -> Result<Arc<Address>> {
        self.book
            .lock()
            .map_err(|_| Error::Unavailable)?
            .clone()
            .ok_or(Error::Unavailable)
    }

    /// Release the exclusive journal of a role that ended. The app may keep
    /// its handle of that role while it starts the next one.
    pub(super) fn close(&self) {
        self.book
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    fn progress<T>(&self, use_progress: impl FnOnce(&mut Progress) -> T) -> T {
        let mut progress = self
            .progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        use_progress(&mut progress)
    }

    /// The last known state stays visible while it cannot be read. Its peer
    /// counts are then unknown.
    pub(super) fn status(&self) -> Option<MobileFleetHubAddress> {
        let fresh = self.book().ok().and_then(|book| {
            self.progress(|progress| describe(&book, progress).ok())
        });
        self.progress(|progress| {
            if let Some(fresh) = fresh {
                progress.shown = Some(fresh);
            } else if let Some(shown) = progress.shown.as_mut() {
                shown.ready_peers = None;
                shown.required_peers = None;
            }
            progress.shown.clone()
        })
    }
}

fn describe(
    book: &Address,
    progress: &Progress,
) -> std::result::Result<MobileFleetHubAddress, RolloverError> {
    use MobileFleetHubAddressPhase as Phase;
    let (generation, _) = book.controller.active()?;
    let pending = book.controller.pending()?;
    let replaced = book.replaced()?;
    let ready = match &pending {
        Some(offer) => staged_peers(book, progress, offer)?,
        None => current_peers(book, progress)?,
    };
    let required = progress.required.as_ref().map(BTreeSet::len);
    let phase = if progress.running.is_some_and(|running| running != generation) {
        Phase::Committed
    } else if pending.is_some() {
        if ready.is_some() && ready == required {
            Phase::Ready
        } else {
            Phase::Preparing
        }
    } else if replaced.is_some() {
        Phase::Draining
    } else {
        Phase::Current
    };
    let count = |peers: Option<usize>| {
        // Without a change there is nothing the peers have to follow.
        peers
            .filter(|_| phase != Phase::Current)
            .and_then(|peers| u32::try_from(peers).ok())
    };
    Ok(MobileFleetHubAddress {
        generation: generation.get(),
        phase,
        ready_peers: count(ready),
        required_peers: count(required),
        candidate_generation: pending
            .as_ref()
            .map(|offer| offer.offer.candidate.generation),
        change_id: pending
            .as_ref()
            .map(|offer| offer.offer.commitment().map(hex::encode))
            .transpose()?,
        expires_at_ms: pending.as_ref().map(|offer| offer.offer.expires_at_ms),
        drain_until_ms: replaced.map(|(_, _, until)| until),
    })
}

/// Required peers that stored this offer and reached this candidate launch.
/// Unknown while the candidate is not published or the list was not read.
fn staged_peers(
    book: &Address,
    progress: &Progress,
    offer: &SignedOffer,
) -> std::result::Result<Option<usize>, RolloverError> {
    let Some(candidate) = progress.candidate.as_ref().filter(|candidate| {
        candidate.published() && candidate.generation.get() == offer.offer.candidate.generation
    }) else {
        return Ok(None);
    };
    let expected = book.controller.staged_checkpoint(offer)?;
    Ok(progress.required.as_ref().map(|required| {
        required
            .iter()
            .filter_map(|peer| progress.reports.get(peer))
            .filter(|report| {
                reached(report, expected, |launch| {
                    launch.same_launch(&candidate.publication)
                })
            })
            .count()
    }))
}

fn reached(
    report: &Report,
    expected: Digest,
    this_launch: impl FnOnce(&OnionPublication) -> bool,
) -> bool {
    report.reply.staged_checkpoint == Some(expected)
        && report.launch.as_ref().is_some_and(this_launch)
}

/// Required peers that applied every decision of this Hub.
fn current_peers(
    book: &Address,
    progress: &Progress,
) -> std::result::Result<Option<usize>, RolloverError> {
    let Some(required) = &progress.required else {
        return Ok(None);
    };
    let mut current = 0;
    for report in required
        .iter()
        .filter_map(|peer| progress.reports.get(peer))
    {
        current += usize::from(book.controller.is_current(&report.reply)?);
    }
    Ok(Some(current))
}

/// Everyone who must follow before an address may change: the workers and
/// other coordinators that are neither revoked nor retired, and always the
/// predecessor.
fn required(
    rows: &[Membership],
    local: &PeerBinding,
    predecessor: &PeerBinding,
) -> BTreeMap<PeerBinding, Role> {
    let mut peers: BTreeMap<_, _> = rows
        .iter()
        .filter(|row| row.revoked.is_none() && row.retirement.is_none())
        .filter(|row| &row.grant.endpoint != local)
        .map(|row| (row.grant.endpoint.clone(), row.grant.role))
        .collect();
    peers.insert(predecessor.clone(), Role::HubCandidate);
    peers
}

fn change_error(error: RolloverError) -> Error {
    match error {
        RolloverError::OutcomeUncertain => Error::OutcomeUnknown,
        RolloverError::Stale | RolloverError::Conflict | RolloverError::Expired => {
            Error::StaleReview
        }
        RolloverError::Storage | RolloverError::Checkpoint | RolloverError::Scope => {
            Error::Storage
        }
        _ => Error::Unavailable,
    }
}

/// The pending change the user confirmed, by its shown id.
fn confirmed(book: &Address, id: &str) -> Result<(SignedOffer, Digest)> {
    let offer = book
        .controller
        .pending()
        .map_err(change_error)?
        .ok_or(Error::StaleReview)?;
    let digest = offer
        .offer
        .commitment()
        .map_err(|_| Error::StaleReview)?;
    if hex::encode(digest) != id {
        return Err(Error::StaleReview);
    }
    Ok((offer, digest))
}

impl Run {
    fn change(&self) -> Result<(&Arc<Change>, Arc<Address>)> {
        let change = self.address.as_ref().ok_or(Error::Unavailable)?;
        Ok((change, change.book()?))
    }

    fn change_allowed(&self) -> Result<()> {
        if self.status()?.phase != MobileFleetHubPhase::Active
            || !self.trust.network_current()
            || stored_pin(&self.custody).as_ref() != Ok(&self.pin)
        {
            return Err(Error::Denied);
        }
        Ok(())
    }

    pub(super) fn prepare_address_change(&self) -> Result<()> {
        let _operation = self.operation.try_lock().map_err(|_| Error::Unavailable)?;
        let (change, book) = self.change()?;
        self.change_allowed()?;
        let prepared = book.prepare().map_err(change_error);
        change.wake.notify_one();
        prepared
    }

    pub(super) async fn commit_address_change(&self, id: &str) -> Result<()> {
        let _operation = self.operation.try_lock().map_err(|_| Error::Unavailable)?;
        let (change, book) = self.change()?;
        let (offer, digest) = confirmed(&book, id)?;
        let peers = self.required_peers().await.ok_or(Error::Unavailable)?;
        self.change_allowed()?;
        let snapshot = book.controller.snapshot().map_err(change_error)?;
        let count = peers.len();
        let ready = change.progress(|progress| {
            progress.required = Some(peers.into_keys().collect());
            staged_peers(&book, progress, &offer)
        });
        if ready.map_err(change_error)? != Some(count) {
            return Err(Error::Unavailable);
        }
        let committed = book
            .controller
            .commit(snapshot.revision(), digest, DRAIN)
            .map_err(change_error);
        change.wake.notify_one();
        committed.map(drop)
    }

    pub(super) fn abort_address_change(&self, id: &str) -> Result<()> {
        let _operation = self.operation.try_lock().map_err(|_| Error::Unavailable)?;
        let (change, book) = self.change()?;
        let (offer, digest) = confirmed(&book, id)?;
        let snapshot = book.controller.snapshot().map_err(change_error)?;
        let aborted = book
            .controller
            .abort(snapshot.revision(), digest)
            .and_then(|_| {
                let generation = LocatorGeneration::new(offer.offer.candidate.generation)
                    .map_err(|_| RolloverError::Invalid)?;
                book.retire(generation)
            })
            .map_err(change_error);
        change.wake.notify_one();
        aborted
    }

    /// `None` is an unread list, never an empty one. The other publication's
    /// handle can hold the short journal lock, so that case is tried again.
    async fn required_peers(&self) -> Option<BTreeMap<PeerBinding, Role>> {
        for attempt in 0..STORE_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(STORE_WAIT).await;
            }
            let view = self.trust.view()?;
            let read = self.store.read(|journal| {
                journal.active()?;
                Ok(required(
                    &journal.snapshot(&view.owner)?.grants,
                    &self.local,
                    &self.source.previous.endpoint,
                ))
            });
            match read {
                Ok(peers) => return Some(peers),
                Err(FleetError::Unavailable) => {}
                Err(_) => return None,
            }
        }
        None
    }
}

pub(super) enum Turn {
    /// The other publication carries the committed address and takes over.
    Switch,
    Stopped,
    End(MobileFleetHubPhase),
}

struct Retry {
    /// `None` while a request is in flight or nothing is left to tell.
    next: Option<Instant>,
    delay: Duration,
}

/// Keep the second publication and the peers in step with the signed chain.
/// The caller ends this through the role's stop token and awaits it, so that
/// no launch or teardown is dropped half way.
pub(super) async fn drive(
    run: &Arc<Run>,
    active: &Live,
    other: &mut Option<Live>,
    launcher: &Launcher,
) -> Turn {
    let Some(change) = &run.address else {
        run.stop.cancelled().await;
        return Turn::Stopped;
    };
    let mut pushes = JoinSet::new();
    let turn = attend(run, change, active, other, launcher, &mut pushes).await;
    pushes.shutdown().await;
    turn
}

type Pushes = JoinSet<(PeerBinding, Option<Report>)>;

async fn attend(
    run: &Arc<Run>,
    change: &Arc<Change>,
    active: &Live,
    other: &mut Option<Live>,
    launcher: &Launcher,
    pushes: &mut Pushes,
) -> Turn {
    let mut retries: BTreeMap<PeerBinding, Retry> = BTreeMap::new();
    let mut subject = None;
    let mut launch_after = Instant::now();
    loop {
        if run.stop.is_cancelled() {
            return Turn::Stopped;
        }
        let Ok(book) = change.book() else {
            return Turn::End(MobileFleetHubPhase::Failed);
        };
        if matches!(
            book.controller.snapshot(),
            Err(RolloverError::OutcomeUncertain)
        ) {
            // Settles on the original image, nothing is signed again. While
            // this fails, neither address serves.
            let _ = book.controller.reconcile();
        }
        let wanted = wanted(change, &book, active.generation).ok();
        if let Some(wanted) = &wanted {
            let generation = wanted.as_ref().map(|(generation, _)| *generation);
            if let Some(live) = other.take_if(|live| {
                !live.publisher.publication().is_live() || Some(live.generation) != generation
            }) {
                if Some(live.generation) == generation {
                    launch_after = Instant::now() + LAUNCH_RETRY;
                }
                // An aborted or replaced address is closed for good before
                // its publication stops.
                if closed(&book, &live, generation).is_ok() {
                    if live.stop().await.is_err() {
                        return Turn::End(MobileFleetHubPhase::TeardownUnconfirmed);
                    }
                } else {
                    *other = Some(live);
                }
            }
            if let Some(live) = other.as_ref() {
                if live.generation != active.generation
                    && book
                        .controller
                        .active()
                        .is_ok_and(|(committed, _)| committed == live.generation)
                {
                    return Turn::Switch;
                }
            } else if let Some((generation, locator)) = wanted {
                if Instant::now() >= launch_after {
                    change.progress(|progress| progress.candidate = None);
                    let prepared = book
                        .route(*generation, locator.clone())
                        .map_err(|_| Error::Storage)
                        .and_then(|route| launcher.prepare(Some(route)));
                    let launched = match prepared {
                        Ok(prepared) => Some(
                            super::launch_role(
                                run,
                                prepared,
                                launcher.phone.clone(),
                                withdrawn(run, change, active.generation, *generation),
                            )
                            .await,
                        ),
                        Err(_) => None,
                    };
                    match launched {
                        Some(Ok(live)) => *other = Some(live),
                        Some(Err(AndroidFleetPublisherError::Onion(
                            OnionError::TeardownUnconfirmed,
                        ))) => {
                            return Turn::End(MobileFleetHubPhase::TeardownUnconfirmed);
                        }
                        Some(Err(_)) | None => launch_after = Instant::now() + LAUNCH_RETRY,
                    }
                    // The change can have been discarded during the launch.
                    continue;
                }
            }
        }
        let next = notify_peers(run, change, &book, active, other.as_ref()).await;
        if let Some((round, peers)) = next {
            if subject.as_ref() != Some(&round.subject) {
                pushes.shutdown().await;
                retries.clear();
                subject = Some(round.subject);
            }
            retries.retain(|peer, _| peers.contains_key(peer));
            let now = Instant::now();
            for (peer, role) in peers {
                let retry = retries.entry(peer.clone()).or_insert(Retry {
                    next: Some(now),
                    delay: PEER_RETRY,
                });
                if retry.next.is_none_or(|next| next > now) {
                    continue;
                }
                let Some(identity) = run.trust.service_identity(&peer, role) else {
                    change.progress(|progress| progress.reports.remove(&peer));
                    retry.next = Some(now + PEER_RETRY);
                    continue;
                };
                retry.next = None;
                let push = push(
                    run.clone(),
                    book.clone(),
                    active.client.clone(),
                    peer.clone(),
                    identity,
                    round.candidate.clone(),
                );
                pushes.spawn(async move { (peer, push.await) });
            }
        }
        drop(book);
        tokio::select! {
            biased;
            () = run.stop.cancelled() => return Turn::Stopped,
            Some(answered) = pushes.join_next(), if !pushes.is_empty() => {
                if let Ok((peer, report)) = answered {
                    record(change, &mut retries, peer, report);
                }
            }
            () = change.wake.notified() => {}
            () = tokio::time::sleep(ROUND) => {}
        }
    }
}

/// The address that must run beside `running`: a committed one that still has
/// to take over, then a live offer, then the replaced one while it drains.
fn wanted(change: &Change, book: &Address, running: LocatorGeneration) -> Step {
    let (generation, locator) = book.controller.active()?;
    if generation != running {
        return Ok(Some((generation, locator)));
    }
    let now = now_ms().ok_or(RolloverError::Invalid)?;
    if let Some(offer) = book.controller.pending()? {
        if !offer.offer.is_live(now) {
            return Ok(None);
        }
        let candidate = &offer.offer.candidate;
        return Ok(Some((
            LocatorGeneration::new(candidate.generation).map_err(|_| RolloverError::Invalid)?,
            candidate
                .locator
                .parse()
                .map_err(|_| RolloverError::Invalid)?,
        )));
    }
    let Some((prior, locator, until)) = book.replaced()? else {
        return Ok(None);
    };
    let followed = change.progress(|progress| {
        Ok::<_, RolloverError>(
            current_peers(book, progress)?.is_some_and(|current| {
                progress
                    .required
                    .as_ref()
                    .is_some_and(|required| required.len() == current)
            }),
        )
    })?;
    if now >= until || followed {
        book.retire(prior)?;
        return Ok(None);
    }
    Ok(Some((prior, locator)))
}

/// Mark the generation unless it can still be needed: it runs again after a
/// failure, or its offer is still waiting for the user's decision.
fn closed(
    book: &Address,
    live: &Live,
    wanted: Option<LocatorGeneration>,
) -> std::result::Result<(), RolloverError> {
    let pending = book
        .controller
        .pending()?
        .map(|offer| offer.offer.candidate.generation);
    if wanted == Some(live.generation) || pending == Some(live.generation.get()) {
        return Ok(());
    }
    book.retire(live.generation)
}

/// Ends when the role stops or this generation is no longer asked for.
async fn withdrawn(
    run: &Run,
    change: &Change,
    running: LocatorGeneration,
    generation: LocatorGeneration,
) {
    loop {
        tokio::select! {
            biased;
            () = run.stop.cancelled() => return,
            () = change.wake.notified() => {}
            () = tokio::time::sleep(ROUND) => {}
        }
        let still = change
            .book()
            .map_err(|_| RolloverError::Storage)
            .and_then(|book| wanted(change, &book, running));
        // An unreadable chain is settled after this launch.
        if still.is_ok_and(|wanted| wanted.is_none_or(|(next, _)| next != generation)) {
            return;
        }
    }
}

#[derive(Eq, PartialEq)]
struct Subject {
    lineage: Digest,
    pending: Option<Digest>,
    launch: Option<u64>,
}

struct Round {
    subject: Subject,
    candidate: Option<Candidate>,
}

/// Publish the current picture for the status and return what the peers have
/// to be told now, if anything.
async fn notify_peers(
    run: &Run,
    change: &Change,
    book: &Address,
    active: &Live,
    other: Option<&Live>,
) -> Option<(Round, BTreeMap<PeerBinding, Role>)> {
    let peers = run.required_peers().await;
    let snapshot = book.controller.snapshot().ok();
    let pending = snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.pending().cloned());
    let candidate = other
        .filter(|live| {
            pending
                .as_ref()
                .is_some_and(|offer| offer.offer.candidate.generation == live.generation.get())
        })
        .map(|live| Candidate {
            generation: live.generation,
            publication: live.publisher.publication().clone(),
            health: live.publisher.status(),
        });
    change.progress(|progress| {
        progress.running = Some(active.generation);
        progress.candidate.clone_from(&candidate);
        progress.required = peers.as_ref().map(|peers| peers.keys().cloned().collect());
    });
    let snapshot = snapshot?;
    // Nothing was ever offered, so no peer needs to know this key yet.
    if snapshot.high_water() == LocatorGeneration::FIRST {
        return None;
    }
    let candidate = candidate.filter(Candidate::published);
    Some((
        Round {
            subject: Subject {
                lineage: snapshot.lineage(),
                pending: pending
                    .map(|offer| offer.offer.commitment())
                    .transpose()
                    .ok()?,
                launch: candidate
                    .as_ref()
                    .map(|candidate| candidate.publication.generation()),
            },
            candidate,
        },
        peers?,
    ))
}

/// Bring one peer up to date over the authenticated Fleet channel. Decisions
/// come first. An offer is sent only for a candidate that is published.
async fn push(
    run: Arc<Run>,
    book: Arc<Address>,
    client: Arc<ProtectedFleetOwnerClient>,
    peer: PeerBinding,
    identity: NodeIdentity,
    candidate: Option<Candidate>,
) -> Option<Report> {
    let current = || run.trust.role_is_current();
    let mut reply = client
        .push_address(&peer, &identity, &HubAddressRequest::State, current)
        .await
        .ok()?;
    let mut launch = None;
    let steps = book.controller.next_steps(&reply).ok()?;
    for step in steps {
        if let HubAddressRequest::Offer { offer } = &step {
            launch = candidate
                .as_ref()
                .filter(|candidate| {
                    candidate.published()
                        && candidate.generation.get() == offer.offer.candidate.generation
                })
                .map(|candidate| candidate.publication.clone());
            if launch.is_none() {
                break;
            }
        }
        reply = client
            .push_address(&peer, &identity, &step, current)
            .await
            .ok()?;
    }
    Some(Report { reply, launch })
}

#[derive(Clone, Copy)]
enum Left {
    Again,
    Refresh,
    Nothing,
}

/// What this answer leaves to do for its peer.
fn left(change: &Change, report: &Report) -> Left {
    let Ok(book) = change.book() else {
        return Left::Again;
    };
    match book.controller.pending() {
        Ok(Some(offer)) => {
            let expected = book.controller.staged_checkpoint(&offer);
            if expected.is_ok_and(|expected| {
                reached(report, expected, OnionPublication::is_live)
            }) {
                Left::Refresh
            } else {
                Left::Again
            }
        }
        Ok(None) if matches!(book.controller.is_current(&report.reply), Ok(true)) => Left::Nothing,
        _ => Left::Again,
    }
}

/// A failed or incomplete answer removes the readiness of this peer.
fn record(
    change: &Change,
    retries: &mut BTreeMap<PeerBinding, Retry>,
    peer: PeerBinding,
    report: Option<Report>,
) {
    let left = report
        .as_ref()
        .map_or(Left::Again, |report| left(change, report));
    if let Some(retry) = retries.get_mut(&peer) {
        let wait = match left {
            Left::Again => Some(retry.delay),
            Left::Refresh => Some(PEER_REFRESH),
            Left::Nothing => None,
        };
        retry.delay = match left {
            Left::Again => (retry.delay * 2).min(PEER_RETRY_MAX),
            Left::Refresh | Left::Nothing => PEER_RETRY,
        };
        retry.next = wait.map(|wait| Instant::now() + wait);
    }
    change.progress(|progress| match report {
        Some(report) => {
            progress.reports.insert(peer, report);
        }
        None => {
            progress.reports.remove(&peer);
        }
    });
}

#[cfg(test)]
mod tests;
