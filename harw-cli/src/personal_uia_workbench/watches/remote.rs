//! Reads the source of a watch on another server of the same owner, and
//! whether that server answers at all.
//!
//! The only carrier is this computer's own enrolment at that server, which the
//! `hosts` tools use as well. That server decides with its existing rights what
//! is read there. Nothing here asks for a right, writes there or opens a
//! listener.
//!
//! A pass or a request never waits for the network. It gets the last answer
//! and may start one visit in the background. A visit covers every question
//! about its server, and at most one is open for each. There is no timer, so
//! without a watch nothing is asked. A lost answer costs only a new visit.
//!
//! Only an explicit answer says that a source is missing, and only if two
//! complete visits in a row agree. Once the server was called, everything else
//! is not reachable. If this computer could not even open its connection, that
//! says nothing about the server, so only the next visit waits longer. Nothing
//! is logged here.

use std::{
    collections::BTreeMap,
    mem,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use harw_ops::workbench::watch::{Condition, Observation, Reading};
use harw_protocol::uia::{
    ASSISTANT_WORK_PAGE, AssistantCapability, AssistantInstanceKey, AssistantPresentationSnapshot,
    AssistantScope, AssistantSessionAction, AssistantSessionResult, AssistantSessionRight,
    AssistantSessionRow, AssistantSessionScope, AssistantSessionState, AssistantWatchRefusal,
    AssistantWatchSource, AssistantWorkGap, AssistantWorkListAction, AssistantWorkListResult,
    AssistantWorkRow,
};
use harw_tui::hosted::HostedConnector as _;
use harw_types::{ContentDigest, NodeId, SessionId, WorkId};
use harwness_sdk::{
    AssistantPresentationClient, PersonalUiaSelection, RemoteCallErrorKind, RemoteConnectError,
    RemoteConnectErrorKind, RemoteConnectStage, RolloverFailure, SdkError,
};
use jiff::Timestamp;
use tokio::{
    runtime::{Handle, RuntimeFlavor},
    task::AbortHandle,
    time::timeout,
};

use super::{shown, work_state};
use crate::{
    attach_cmd::{
        hosted::{PinnedSource, discovery, enrolled_aliases},
        require_unmanaged_alias,
    },
    personal_uia_capabilities::activity::list::WorkTarget,
    personal_uia_workbench::digest,
};

/// A question counts this long. It is longer than the interval of the passes.
const ASKED: Duration = Duration::from_secs(120);
/// An older reading says nothing about now, equal to the limit of the engine.
const USABLE: Duration = Duration::from_secs(600);
/// A request may ask again after this time, also during a longer pause.
const RETRY: Duration = Duration::from_secs(60);
const VISIT: Duration = Duration::from_secs(120);
const CHECK: Duration = Duration::from_secs(10);
/// Assistants of the owner on one server that are asked in one visit.
const CANDIDATES: usize = 4;
/// The other server cuts its list of sessions here without saying so.
const SESSIONS: usize = 512;
const WORK_PAGES: usize = 5;

/// One answer with its own time, which is before the visit that brought it.
pub(super) struct Answer {
    pub(super) at: Timestamp,
    pub(super) observation: Observation,
    pub(super) label: Option<String>,
}

pub(super) enum Look {
    Seen(Answer),
    /// There is no answer yet. This says nothing about the source.
    Asking,
    Refused(AssistantWatchRefusal),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Ask {
    /// The regular pass over the stored watches.
    Pass,
    /// A request for a new watch.
    Create,
}

/// One server as one owner reaches it from one home.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    home: PathBuf,
    tenant: String,
    user: String,
    node: String,
}

static BOARD: Mutex<BTreeMap<Key, Server>> = Mutex::new(BTreeMap::new());
/// Numbers the visits, so that a late one never answers for another.
static SERIAL: AtomicU64 = AtomicU64::new(0);

/// What a visit found out about one source.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Seen {
    Reading {
        reading: Reading,
        label: Option<String>,
    },
    /// The server let this computer see no such source.
    Absent,
    NotOffered,
    Unreachable,
}

impl Seen {
    fn refusal(&self) -> Option<AssistantWatchRefusal> {
        match self {
            Self::Reading { .. } => None,
            Self::Absent => Some(AssistantWatchRefusal::NoRight),
            Self::NotOffered => Some(AssistantWatchRefusal::NotOffered),
            Self::Unreachable => Some(AssistantWatchRefusal::NotReachable),
        }
    }

    /// How much is left open. A source is missing only if nothing is.
    fn doubt(&self) -> u8 {
        match self {
            Self::Reading { .. } | Self::Absent => 0,
            Self::NotOffered => 1,
            Self::Unreachable => 2,
        }
    }
}

struct Outcome {
    at: Timestamp,
    kept: Instant,
    seen: Seen,
}

struct Want {
    source: AssistantWatchSource,
    asked: Instant,
    result: Option<Outcome>,
    /// Complete visits in a row which did not find the source.
    absent: u8,
}

impl Want {
    fn answer(&self, ask: Ask, now: Instant) -> Look {
        let Some(outcome) = &self.result else {
            return Look::Asking;
        };
        let age = now.saturating_duration_since(outcome.kept);
        let seen = |observation, label| {
            Look::Seen(Answer {
                at: outcome.at,
                observation,
                label,
            })
        };
        match (&outcome.seen, ask) {
            (Seen::Reading { reading, label }, _) if age <= USABLE => {
                seen(Observation::Readings(vec![reading.clone()]), label.clone())
            }
            (Seen::Unreachable | Seen::NotOffered, Ask::Pass) => {
                seen(Observation::Unavailable, None)
            }
            (Seen::Absent, Ask::Pass) if self.absent >= 2 => seen(Observation::Lost, None),
            (other, Ask::Create) if age < RETRY => {
                other.refusal().map_or(Look::Asking, Look::Refused)
            }
            _ => Look::Asking,
        }
    }

    /// Keep the newest result. Tells whether it is a new reading.
    fn keep(&mut self, seen: Seen, at: Timestamp, now: Instant) -> bool {
        let moved = match (&seen, self.result.as_ref().map(|last| &last.seen)) {
            (Seen::Reading { reading, .. }, Some(Seen::Reading { reading: last, .. })) => {
                reading != last
            }
            (Seen::Reading { .. }, _) => true,
            _ => false,
        };
        self.absent = if seen == Seen::Absent {
            self.absent.saturating_add(1)
        } else {
            0
        };
        self.result = Some(Outcome {
            at,
            kept: now,
            seen,
        });
        moved
    }
}

struct Open {
    serial: u64,
    task: Option<AbortHandle>,
}

/// One other server with every question about it.
#[derive(Default)]
struct Server {
    wants: BTreeMap<ContentDigest, Want>,
    /// Kept between visits, so that Tor starts only once. Never one on a
    /// managed route, see [`Guard`].
    link: Option<Link>,
    open: Option<Open>,
    started: Option<Instant>,
    not_before: Option<Instant>,
    failures: u32,
    quiet: u32,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(task) = self.open.take().and_then(|open| open.task) {
            task.abort();
        }
    }
}

impl Server {
    /// Answer from the last visit. The number is that of a visit which the
    /// caller has to start now.
    fn ask(
        &mut self,
        key: ContentDigest,
        source: &AssistantWatchSource,
        ask: Ask,
        now: Instant,
    ) -> (Look, Option<u64>) {
        let want = self.wants.entry(key).or_insert_with(|| Want {
            source: source.clone(),
            asked: now,
            result: None,
            absent: 0,
        });
        want.asked = now;
        let answer = want.answer(ask, now);
        let new = want.result.is_none() && self.failures == 0;
        let due = self.not_before.is_none_or(|at| now >= at);
        let again = ask == Ask::Create
            && matches!(answer, Look::Asking)
            && self
                .started
                .is_none_or(|at| now.saturating_duration_since(at) >= RETRY);
        if self.open.is_some() {
            return (answer, None);
        }
        if !(new || due || again) {
            let answer = match (answer, ask) {
                // Nobody is asked during the pause, so waiting would not help.
                (Look::Asking, Ask::Create) => Look::Refused(AssistantWatchRefusal::NotReachable),
                (answer, _) => answer,
            };
            return (answer, None);
        }
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        self.started = Some(now);
        self.open = Some(Open { serial, task: None });
        (answer, Some(serial))
    }

    /// Take over what the open visit found. Returns the link it replaces.
    fn settle(&mut self, report: &Report, link: Option<Link>, now: Instant) -> Option<Link> {
        self.open = None;
        let mut moved = false;
        for (key, want) in &mut self.wants {
            // Without a result the question came after the answers.
            if let Some(seen) = report.found.get(key).or(report.rest.as_ref()) {
                moved |= want.keep(seen.clone(), report.at, now);
            }
        }
        if report.failed() {
            self.failures = self.failures.saturating_add(1);
            self.quiet = 0;
        } else {
            self.failures = 0;
            self.quiet = if moved {
                0
            } else {
                self.quiet.saturating_add(1)
            };
        }
        self.not_before = now.checked_add(pause(self.failures, self.quiet));
        mem::replace(&mut self.link, link)
    }
}

/// Time between two visits, longer after each failure and while nothing
/// changes. Without a failure it stays below the time after which a source
/// counts as stale.
fn pause(failures: u32, quiet: u32) -> Duration {
    let (first, longest, doubled): (u64, u64, u32) = match failures.checked_sub(1) {
        Some(more) => (90, 900, more),
        None => (60, 300, quiet),
    };
    Duration::from_secs((first << doubled.min(4)).min(longest))
}

/// Drop every question that nobody asks any more, and servers without one.
fn expire(board: &mut BTreeMap<Key, Server>, now: Instant) -> Vec<Server> {
    for server in board.values_mut() {
        server
            .wants
            .retain(|_, want| now.saturating_duration_since(want.asked) < ASKED);
    }
    let idle = board
        .iter()
        .filter(|(_, server)| server.wants.is_empty())
        .map(|(key, _)| key.clone())
        .collect::<Vec<_>>();
    idle.iter().filter_map(|key| board.remove(key)).collect()
}

/// Called before each pass. It also ends the Tor client of a server which is
/// not watched any more.
pub(super) fn sweep() {
    let ended = BOARD
        .lock()
        .map(|mut board| expire(&mut board, Instant::now()));
    // Only after the lock is free again.
    drop(ended);
}

fn forget(key: &Key) {
    let ended = BOARD.lock().map(|mut board| board.remove(key));
    drop(ended);
}

/// The Tor client needs the worker threads of the gateway.
fn runtime() -> Option<Handle> {
    Handle::try_current()
        .ok()
        .filter(|handle| handle.runtime_flavor() == RuntimeFlavor::MultiThread)
}

/// The node is part of the key, so equal IDs on two servers never meet.
fn want_key(node: &NodeId, source: &AssistantWatchSource) -> Option<ContentDigest> {
    digest(&("harw.personal-uia.watch-remote/v1", node, source)).ok()
}

/// The server to ask about this source, if it can be watched there at all.
fn elsewhere<'a>(source: &'a AssistantWatchSource, own: &NodeId) -> Option<&'a NodeId> {
    source
        .node()
        .filter(|node| source.elsewhere() && *node != own)
}

/// What is known about a source on another server. This reads a few local
/// files and never waits for the network.
pub(super) fn look(
    home: &Path,
    owner: &AssistantScope,
    own: &NodeId,
    source: &AssistantWatchSource,
    ask: Ask,
) -> Look {
    let unknown = || match ask {
        Ask::Pass => Look::Asking,
        Ask::Create => Look::Refused(AssistantWatchRefusal::NotReachable),
    };
    let Some(node) = elsewhere(source, own) else {
        return Look::Refused(AssistantWatchRefusal::NotOffered);
    };
    let key = Key {
        home: home.to_owned(),
        tenant: owner.tenant.as_str().to_owned(),
        user: owner.user_id.clone(),
        node: node.as_str().to_owned(),
    };
    // Checked every time, so a removed enrolment also ends a kept answer.
    let Ok(aliases) = enrolled_aliases() else {
        return unknown();
    };
    let Some((_, alias)) = aliases.into_iter().find(|(known, _)| *known == key.node) else {
        forget(&key);
        return Look::Refused(AssistantWatchRefusal::NotConnected);
    };
    if ask == Ask::Create && matches!(source, AssistantWatchSource::Node { .. }) {
        // A server may be added while it is off.
        return Look::Seen(Answer {
            at: Timestamp::now(),
            observation: Observation::Unavailable,
            label: None,
        });
    }
    let (Some(runtime), Some(wanted)) = (runtime(), want_key(node, source)) else {
        return unknown();
    };
    let (answer, serial) = {
        let Ok(mut board) = BOARD.lock() else {
            return Look::Asking;
        };
        board
            .entry(key.clone())
            .or_default()
            .ask(wanted, source, ask, Instant::now())
    };
    if let Some(serial) = serial {
        start(
            &runtime,
            Visit {
                key,
                serial,
                alias,
                node: node.clone(),
                owner: owner.clone(),
            },
        );
    }
    answer
}

/// Start the visit without holding the board.
fn start(runtime: &Handle, visit: Visit) {
    let (key, serial) = (visit.key.clone(), visit.serial);
    let task = runtime.spawn(visit.run()).abort_handle();
    let Ok(mut board) = BOARD.lock() else {
        return;
    };
    let open = board
        .get_mut(&key)
        .and_then(|server| server.open.as_mut())
        .filter(|open| open.serial == serial);
    if let Some(open) = open {
        open.task = Some(task);
        return;
    }
    drop(board);
    // It is over already, or its last question went away meanwhile.
    task.abort();
}

/// What one visit found out. If the server was never called, it stays as it
/// begins and answers nothing.
struct Report {
    at: Timestamp,
    called: bool,
    found: BTreeMap<ContentDigest, Seen>,
    /// The answer to all other questions. None before the call, and once each
    /// question has its own.
    rest: Option<Seen>,
}

impl Report {
    fn new(at: Timestamp) -> Self {
        Self {
            at,
            called: false,
            found: BTreeMap::new(),
            rest: None,
        }
    }

    /// The server is called now. Until it answers it counts as not reachable.
    fn call(&mut self) {
        self.called = true;
        self.rest = Some(Seen::Unreachable);
    }

    fn withdraw(&mut self) {
        self.found.clear();
        self.rest = self.called.then_some(Seen::Unreachable);
    }

    /// Whether the visit ended without any answer of the server.
    fn failed(&self) -> bool {
        !self.called || self.rest == Some(Seen::Unreachable)
    }

    /// The server has answered. This stands, whatever happens to the rest.
    fn answered(&mut self, wants: &[(ContentDigest, AssistantWatchSource)]) {
        self.rest = None;
        self.found = wants
            .iter()
            .map(|(key, source)| {
                let seen = match source {
                    AssistantWatchSource::Node { .. } => node_seen(*key),
                    _ => Seen::Unreachable,
                };
                (*key, seen)
            })
            .collect();
    }
}

/// Stores the result of a visit, also if it ended early.
struct Guard {
    key: Key,
    serial: u64,
    report: Report,
    link: Option<Link>,
    /// The enrolment was still the same after the last answer.
    current: bool,
    /// The next visit may use the link again. One on a managed route holds the
    /// only lease of its alias on this computer, so it ends with the visit.
    /// Otherwise no other client could use that route while a watch exists.
    keep: bool,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let mut link = self.link.take();
        if !self.current {
            self.report.withdraw();
        }
        if !(self.current && self.keep) {
            // Before the board allows the next visit.
            link = None;
        }
        let replaced = {
            let Ok(mut board) = BOARD.lock() else {
                return;
            };
            let server = board.get_mut(&self.key).filter(|server| {
                server
                    .open
                    .as_ref()
                    .is_some_and(|open| open.serial == self.serial)
            });
            match server {
                Some(server) => server.settle(&self.report, link, Instant::now()),
                None => link,
            }
        };
        drop(replaced);
    }
}

/// The pinned connection to one server.
#[derive(Clone)]
struct Link {
    source: Arc<PinnedSource>,
    client: Arc<AssistantPresentationClient>,
}

impl Link {
    async fn open(home: &Path, alias: &str, node: &NodeId) -> Option<Self> {
        let (source, _) = discovery::web_source(home, alias).await.ok()?;
        // The alias may have moved to another server since it was read.
        if source.node() != node.as_str() {
            return None;
        }
        let client = discovery::client(&source).await.ok()?;
        Some(Self {
            source,
            client: Arc::new(client),
        })
    }

    async fn current(&self) -> bool {
        discovery::verify(&self.source).await.is_ok()
    }
}

/// How a server took the first question of a visit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Contact {
    /// The authenticated server answered, but not with a usable directory.
    Answered,
    /// The authenticated server refuses this computer.
    Refused,
    Silent,
}

/// A refusal that the authenticated server itself has spoken. One of the Tor
/// network or of the local settings is none.
fn refused_there(error: &RemoteConnectError, kinds: &[RemoteConnectErrorKind]) -> bool {
    matches!(
        error.stage(),
        RemoteConnectStage::Upgrade | RemoteConnectStage::SessionHello
    ) && kinds.contains(&error.kind())
}

fn contact(error: &SdkError) -> Contact {
    use RemoteCallErrorKind as Call;
    use RemoteConnectErrorKind as Connect;
    match error {
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error))
            if refused_there(
                error,
                &[Connect::AuthorityDenied, Connect::AuthorityRevoked],
            ) =>
        {
            Contact::Refused
        }
        SdkError::RemoteCall(Call::AuthorityDenied | Call::AuthorityRevoked) => Contact::Refused,
        SdkError::RemoteCall(Call::Transport) => Contact::Silent,
        SdkError::RemoteCall(_) => Contact::Answered,
        _ => Contact::Silent,
    }
}

/// A call which the server does not offer to this computer. A revoked one may
/// only have met a change, so it says nothing.
fn declined(error: &SdkError) -> Seen {
    use RemoteConnectErrorKind as Connect;
    match error {
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error))
            if refused_there(
                error,
                &[Connect::AuthorityDenied, Connect::UnsupportedRoute],
            ) =>
        {
            Seen::NotOffered
        }
        SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied) => Seen::NotOffered,
        _ => Seen::Unreachable,
    }
}

/// One source which no assistant there has shown yet.
struct Missing<T> {
    key: ContentDigest,
    id: T,
    /// Absent as long as each assistant said so.
    seen: Seen,
}

impl<T> Missing<T> {
    fn new(key: ContentDigest, id: T) -> Self {
        Self {
            key,
            id,
            seen: Seen::Absent,
        }
    }

    fn note(&mut self, seen: &Seen) {
        if seen.doubt() > self.seen.doubt() {
            self.seen = seen.clone();
        }
    }
}

fn note_all<T>(missing: &mut [Missing<T>], seen: &Seen) {
    for open in missing {
        open.note(seen);
    }
}

/// Takes every source which these rows show off the list.
fn take<T, R>(
    missing: &mut Vec<Missing<T>>,
    report: &mut Report,
    rows: &[R],
    is: impl Fn(&T, &R) -> bool,
    seen: impl Fn(ContentDigest, &R) -> Seen,
) {
    missing.retain(|open| {
        let Some(row) = rows.iter().find(|row| is(&open.id, row)) else {
            return true;
        };
        report.found.insert(open.key, seen(open.key, row));
        false
    });
}

/// One assistant of the owner on the other server.
struct Seat<'a> {
    client: &'a AssistantPresentationClient,
    selection: PersonalUiaSelection,
    instance: AssistantInstanceKey,
    grant_revision: NonZeroU64,
}

/// The issuer differs for each server, so the same owner is the same user of
/// the same tenant.
fn ours(row: &AssistantPresentationSnapshot, owner: &AssistantScope, node: &NodeId) -> bool {
    row.instance.coordinator.node == *node
        && row.instance.key.scope.tenant == owner.tenant
        && row.instance.key.scope.user_id == owner.user_id
}

struct Visit {
    key: Key,
    serial: u64,
    alias: String,
    node: NodeId,
    owner: AssistantScope,
}

impl Visit {
    async fn run(self) {
        let mut guard = Guard {
            key: self.key.clone(),
            serial: self.serial,
            // Before the visit, so that a later change has a later time.
            report: Report::new(Timestamp::now()),
            link: self.link(),
            current: false,
            keep: false,
        };
        // What was found until the time ran out stays valid.
        let _ = timeout(VISIT, self.read(&mut guard.link, &mut guard.report)).await;
        let current = match &guard.link {
            Some(link) => timeout(CHECK, link.current()).await.unwrap_or(false),
            None => false,
        };
        guard.current = current;
        guard.keep = require_unmanaged_alias(&self.key.home, &self.alias).is_ok();
    }

    fn link(&self) -> Option<Link> {
        BOARD
            .lock()
            .ok()?
            .get(&self.key)
            .and_then(|server| server.link.clone())
    }

    /// Every question that is open right now, also one from after the start.
    fn wants(&self) -> Vec<(ContentDigest, AssistantWatchSource)> {
        let now = Instant::now();
        let Ok(board) = BOARD.lock() else {
            return Vec::new();
        };
        board.get(&self.key).map_or_else(Vec::new, |server| {
            server
                .wants
                .iter()
                .filter(|(_, want)| now.saturating_duration_since(want.asked) < ASKED)
                .map(|(key, want)| (*key, want.source.clone()))
                .collect()
        })
    }

    async fn read(&self, link: &mut Option<Link>, report: &mut Report) {
        let kept = match link.as_ref() {
            Some(link) => link.current().await,
            None => false,
        };
        if !kept {
            *link = None;
            *link = Link::open(&self.key.home, &self.alias, &self.node).await;
        }
        let Some(link) = link.as_ref() else {
            return;
        };
        let rows = match self.directory(link, report).await {
            Ok(rows) => rows,
            Err(Contact::Silent) => return,
            Err(Contact::Refused) => {
                report.rest = Some(Seen::Absent);
                return;
            }
            Err(Contact::Answered) => {
                report.answered(&self.wants());
                return;
            }
        };
        let wants = self.wants();
        report.answered(&wants);
        let (mut sessions, mut jobs) = (Vec::new(), Vec::new());
        for (key, source) in wants {
            match source {
                AssistantWatchSource::Session { session, .. } => {
                    sessions.push(Missing::new(key, session));
                }
                AssistantWatchSource::Job { job, .. } => jobs.push(Missing::new(key, job)),
                // Answered, or never asked elsewhere.
                _ => {}
            }
        }
        let mut candidates = rows
            .into_iter()
            .filter(|row| ours(row, &self.owner, &self.node))
            .collect::<Vec<_>>();
        if candidates.len() > CANDIDATES {
            candidates.truncate(CANDIDATES);
            note_all(&mut sessions, &Seen::Unreachable);
            note_all(&mut jobs, &Seen::Unreachable);
        }
        for row in candidates {
            if sessions.is_empty() && jobs.is_empty() {
                break;
            }
            self.assistant(link, row, &mut sessions, &mut jobs, report)
                .await;
        }
        let sessions = sessions.into_iter().map(|open| (open.key, open.seen));
        let jobs = jobs.into_iter().map(|open| (open.key, open.seen));
        report.found.extend(sessions.chain(jobs));
    }

    /// The complete directory of what this computer may see there.
    async fn directory(
        &self,
        link: &Link,
        report: &mut Report,
    ) -> Result<Vec<AssistantPresentationSnapshot>, Contact> {
        let mut roster = discovery::Roster::start().ok_or(Contact::Silent)?;
        loop {
            if !link.current().await {
                return Err(Contact::Silent);
            }
            report.call();
            let page = link
                .client
                .discover(roster.request())
                .await
                .map_err(|error| contact(&error))?;
            if !link.current().await {
                return Err(Contact::Silent);
            }
            if let Some(rows) = roster.accept(page).map_err(|()| Contact::Answered)? {
                return Ok(rows);
            }
        }
    }

    /// Ask one assistant for everything that is still missing.
    async fn assistant(
        &self,
        link: &Link,
        row: AssistantPresentationSnapshot,
        sessions: &mut Vec<Missing<SessionId>>,
        jobs: &mut Vec<Missing<WorkId>>,
        report: &mut Report,
    ) {
        let instance = row.instance.key.clone();
        let mut selection = PersonalUiaSelection::default();
        let permissions = match selection.select(row) {
            Ok(()) => link
                .client
                .permissions(&selection)
                .await
                .map_err(|error| declined(&error)),
            Err(_) => Err(Seen::Unreachable),
        };
        let permissions = match permissions {
            Ok(permissions) => permissions,
            Err(seen) => {
                note_all(sessions, &seen);
                note_all(jobs, &seen);
                return;
            }
        };
        let seat = Seat {
            client: &link.client,
            selection,
            instance,
            grant_revision: permissions.grant_revision,
        };
        if !sessions.is_empty() {
            self.sessions(&seat, sessions, report).await;
        }
        // Without this right the assistant shows no work, so none is missed.
        if !jobs.is_empty()
            && permissions
                .capabilities
                .contains(&AssistantCapability::ObserveActivity)
        {
            seat.jobs(jobs, report).await;
        }
    }

    async fn sessions(
        &self,
        seat: &Seat<'_>,
        missing: &mut Vec<Missing<SessionId>>,
        report: &mut Report,
    ) {
        let (sharing, scope) = match self.visible(seat).await {
            Ok(Some(found)) => found,
            // No right at all, so this assistant shows no session.
            Ok(None) => return,
            Err(seen) => {
                note_all(missing, &seen);
                return;
            }
        };
        let covered = missing
            .iter()
            .filter(|open| scope.covers(&open.id))
            .map(|open| open.key)
            .collect::<Vec<_>>();
        if covered.is_empty() {
            return;
        }
        let seen = self
            .session_pages(seat, sharing, &covered, missing, report)
            .await;
        for open in missing
            .iter_mut()
            .filter(|open| covered.contains(&open.key))
        {
            open.note(&seen);
        }
    }

    /// Which sessions the other server lets this computer see, as it says now.
    async fn visible(
        &self,
        seat: &Seat<'_>,
    ) -> Result<Option<(NonZeroU64, AssistantSessionScope)>, Seen> {
        let reply = seat
            .client
            .session_control(
                &seat.selection,
                seat.grant_revision,
                None,
                self.node.clone(),
                AssistantSessionAction::Inspect {},
            )
            .await
            .map_err(|error| declined(&error))?;
        if matches!(reply.result, AssistantSessionResult::Unsupported {}) {
            return Err(Seen::NotOffered);
        }
        let sharing = reply.sharing_revision;
        Ok(reply
            .rights
            .into_iter()
            .find(|grant| grant.right == AssistantSessionRight::ObserveMetadata)
            .map(|grant| (sharing, grant.scope)))
    }

    /// Read the list until every covered session is found. The answer is about
    /// those which are not.
    async fn session_pages(
        &self,
        seat: &Seat<'_>,
        sharing: NonZeroU64,
        covered: &[ContentDigest],
        missing: &mut Vec<Missing<SessionId>>,
        report: &mut Report,
    ) -> Seen {
        let mut offset = 0;
        // A session that changes meanwhile moves to the first page, so this
        // one is read again after the last.
        let mut last = false;
        loop {
            let reply = seat
                .client
                .session_control(
                    &seat.selection,
                    seat.grant_revision,
                    Some(sharing),
                    self.node.clone(),
                    AssistantSessionAction::List { offset },
                )
                .await;
            let (rows, next) = match reply.map(|reply| reply.result) {
                Ok(AssistantSessionResult::Sessions { rows, next_offset }) => (rows, next_offset),
                Ok(AssistantSessionResult::NotGranted { .. }) => return Seen::Absent,
                Ok(AssistantSessionResult::Unsupported {}) => return Seen::NotOffered,
                Ok(_) => return Seen::Unreachable,
                Err(error) => return declined(&error),
            };
            take(
                missing,
                report,
                &rows,
                |id, row| row.session == *id,
                session_seen,
            );
            if last || !missing.iter().any(|open| covered.contains(&open.key)) {
                return Seen::Absent;
            }
            match next {
                Some(next) if next > offset => offset = next,
                Some(_) => return Seen::Unreachable,
                None if !complete(offset, rows.len()) => return Seen::Unreachable,
                None if offset == 0 => return Seen::Absent,
                None => {
                    offset = 0;
                    last = true;
                }
            }
        }
    }
}

/// Whether a list which ends here can have left out nothing.
fn complete(offset: u16, rows: usize) -> bool {
    usize::from(offset).saturating_add(rows) < SESSIONS
}

/// How this assistant names the work of a job. Only one of them exists.
fn handles(instance: &AssistantInstanceKey, job: &WorkId) -> Option<[String; 2]> {
    let driver = WorkTarget::Driver { job: job.clone() };
    // The trigger is no part of the name.
    let cycle = WorkTarget::Cycle {
        trigger: job.clone(),
        job: job.clone(),
    };
    Some([driver.handle(instance).ok()?, cycle.handle(instance).ok()?])
}

impl Seat<'_> {
    async fn work(
        &self,
        action: AssistantWorkListAction,
    ) -> Result<AssistantWorkListResult, SdkError> {
        self.client
            .work_list(&self.selection, self.grant_revision, action)
            .await
            .map(|reply| reply.result)
    }

    async fn jobs(&self, missing: &mut Vec<Missing<WorkId>>, report: &mut Report) {
        let seen = self.job_pages(missing, report).await;
        note_all(missing, &seen);
    }

    /// Look for the jobs in the newest pages and then for each one by its
    /// name. The answer is about those which are not found.
    async fn job_pages(&self, missing: &mut Vec<Missing<WorkId>>, report: &mut Report) -> Seen {
        let named = |job: &WorkId, row: &AssistantWorkRow| {
            handles(&self.instance, job).is_some_and(|names| names.contains(&row.work))
        };
        let mut unread = false;
        let mut after = None;
        for page in 0..WORK_PAGES {
            let action = AssistantWorkListAction::Page {
                state: None,
                after: after.take(),
                limit: ASSISTANT_WORK_PAGE,
            };
            let (rows, next) = match self.work(action).await {
                Ok(AssistantWorkListResult::Page { rows, next, gaps }) => {
                    unread |= gaps.iter().any(|gap| {
                        matches!(
                            gap,
                            AssistantWorkGap::JobsUnreadable | AssistantWorkGap::ScanLimit
                        )
                    });
                    (rows, next)
                }
                Ok(AssistantWorkListResult::Detail { .. }) => return Seen::Unreachable,
                Err(error) => return declined(&error),
            };
            take(missing, report, &rows, named, work_seen);
            if missing.is_empty() {
                return Seen::Absent;
            }
            after = next;
            if after.is_none() {
                // One page is one moment. Between two of them a row may move.
                if page == 0 {
                    return absent(unread);
                }
                break;
            }
        }
        let jobs = missing
            .iter()
            .map(|open| open.id.clone())
            .collect::<Vec<_>>();
        for job in jobs {
            let Some(names) = handles(&self.instance, &job) else {
                return Seen::Unreachable;
            };
            for work in names {
                match self.work(AssistantWorkListAction::Detail { work }).await {
                    // Only the row counts. The rest is dropped unread.
                    Ok(AssistantWorkListResult::Detail { detail }) => {
                        take(missing, report, &[detail.row], named, work_seen);
                        break;
                    }
                    Err(SdkError::RemoteCall(RemoteCallErrorKind::NotFound)) => {}
                    Ok(AssistantWorkListResult::Page { .. }) => return Seen::Unreachable,
                    Err(error) => return declined(&error),
                }
            }
        }
        absent(unread)
    }
}

/// A job which could not be read there is not missing.
fn absent(unread: bool) -> Seen {
    if unread {
        Seen::Unreachable
    } else {
        Seen::Absent
    }
}

/// Always the same, so that being reachable is no event itself.
fn node_seen(key: ContentDigest) -> Seen {
    Seen::Reading {
        reading: Reading {
            key,
            state: Condition::Idle,
            changed_at: Timestamp::UNIX_EPOCH,
            revision: 0,
            title: ContentDigest::of(b""),
            shared: None,
        },
        label: None,
    }
}

fn session_state(state: AssistantSessionState) -> Condition {
    use AssistantSessionState as S;
    match state {
        S::Idle => Condition::Idle,
        S::Running | S::WaitingForChild | S::Queued => Condition::Active,
        S::WaitingForApproval => Condition::Waiting,
        S::Interrupted => Condition::Blocked,
        S::Failed => Condition::Failed,
        S::Closed => Condition::Ended,
        S::Unknown => Condition::Stale,
    }
}

fn session_seen(key: ContentDigest, row: &AssistantSessionRow) -> Seen {
    Seen::Reading {
        reading: Reading {
            key,
            state: session_state(row.state),
            changed_at: row.updated_at,
            revision: 0,
            title: ContentDigest::of(row.name.as_deref().unwrap_or_default().as_bytes()),
            shared: None,
        },
        label: shown(row.name.as_deref()),
    }
}

/// The inbox entry of the work notice belongs to the other server, so it is
/// never shared.
fn work_seen(key: ContentDigest, row: &AssistantWorkRow) -> Seen {
    Seen::Reading {
        reading: Reading {
            key,
            state: work_state(row),
            changed_at: row.updated_at,
            revision: row.revision,
            title: ContentDigest::of(b""),
            shared: None,
        },
        label: shown(row.title.as_deref()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(1_800_000_000 + second)?)
    }

    fn later(from: Instant, seconds: u64) -> Instant {
        from + Duration::from_secs(seconds)
    }

    fn node(name: &str) -> TestResult<NodeId> {
        Ok(NodeId::try_from_str(name)?)
    }

    fn session(on: &str, id: &str) -> TestResult<(ContentDigest, AssistantWatchSource)> {
        let on = node(on)?;
        let source = AssistantWatchSource::Session {
            node: Some(on.clone()),
            session: id.try_into()?,
        };
        Ok((want_key(&on, &source).ok_or("key")?, source))
    }

    fn row(id: &str, state: AssistantSessionState, second: i64) -> TestResult<AssistantSessionRow> {
        Ok(AssistantSessionRow {
            session: id.try_into()?,
            revision: 1,
            name: Some("Nightly build".into()),
            state,
            created_at: None,
            updated_at: at(second)?,
        })
    }

    fn work(id: &str) -> TestResult<AssistantWorkRow> {
        Ok(serde_json::from_value(json!({
            "work": id, "kind": "job", "title": "Build", "state": "blocked",
            "waiting": "approval", "revision": 4, "updated_at": at(5)?,
        }))?)
    }

    fn owner() -> TestResult<AssistantScope> {
        Ok(serde_json::from_value(json!({
            "issuer": "own", "issuer_key_fingerprint": vec![1_u8; 32],
            "tenant": "tenant", "user_id": "user",
        }))?)
    }

    fn assistant(on: &str, tenant: &str, user: &str) -> TestResult<AssistantPresentationSnapshot> {
        Ok(serde_json::from_value(json!({
            "instance": {
                "key": {
                    "scope": {
                        "issuer": on, "issuer_key_fingerprint": vec![2_u8; 32],
                        "tenant": tenant, "user_id": user,
                    },
                    "instance_id": "assistant",
                },
                "coordinator": {
                    "node": on, "key_fingerprint": vec![2_u8; 32], "epoch": 1,
                },
            },
            "display_name": "Assistant",
            "definition": {"id": "definition", "revision": 1, "digest": "ab".repeat(32)},
            "config_revision": 1,
            "availability": "available",
            "last_verified_unix": 1,
            "capabilities": ["discover"],
        }))?)
    }

    /// The result of one visit which answered every question alike.
    fn report(seen: Seen, second: i64) -> TestResult<Report> {
        let mut report = Report::new(at(second)?);
        report.call();
        report.rest = Some(seen);
        Ok(report)
    }

    /// The result of one complete visit.
    fn complete_visit(found: Vec<(ContentDigest, Seen)>, second: i64) -> TestResult<Report> {
        let mut report = Report::new(at(second)?);
        report.call();
        report.rest = None;
        report.found.extend(found);
        Ok(report)
    }

    fn observed(look: &Look) -> Option<&Observation> {
        match look {
            Look::Seen(answer) => Some(&answer.observation),
            Look::Asking | Look::Refused(_) => None,
        }
    }

    fn refusal(look: &Look) -> Option<AssistantWatchRefusal> {
        match look {
            Look::Refused(refusal) => Some(*refusal),
            Look::Seen(_) | Look::Asking => None,
        }
    }

    #[test]
    fn pauses_grow_after_failures_and_while_nothing_changes() {
        let failed = (1..=7).map(|failures| pause(failures, 0).as_secs());
        assert_eq!(
            failed.collect::<Vec<_>>(),
            [90, 180, 360, 720, 900, 900, 900]
        );
        let quiet = (0..=5).map(|quiet| pause(0, quiet).as_secs());
        assert_eq!(quiet.collect::<Vec<_>>(), [60, 120, 240, 300, 300, 300]);
        assert_eq!(pause(u32::MAX, 0).as_secs(), 900);
        assert_eq!(pause(0, u32::MAX).as_secs(), 300);
        assert!(pause(0, u32::MAX) < USABLE);
    }

    #[test]
    fn one_open_visit_covers_every_question_and_the_pause_is_kept() -> TestResult {
        let start = Instant::now();
        let mut server = Server::default();
        let (one, first) = session("b", "one")?;
        let (two, second) = session("b", "two")?;
        let (look, serial) = server.ask(one, &first, Ask::Pass, start);
        assert!(matches!(look, Look::Asking) && serial.is_some());
        for ask in [Ask::Pass, Ask::Create] {
            let (look, serial) = server.ask(two, &second, ask, later(start, 90));
            assert!(matches!(look, Look::Asking) && serial.is_none());
        }

        let idle = |key, second| -> TestResult<(ContentDigest, Seen)> {
            let row = row("any", AssistantSessionState::Idle, second)?;
            Ok((key, session_seen(key, &row)))
        };
        let found = complete_visit(vec![idle(one, 0)?, idle(two, 0)?], 10)?;
        server.settle(&found, None, later(start, 100));
        for (key, source) in [(one, &first), (two, &second)] {
            let (look, serial) = server.ask(key, source, Ask::Pass, later(start, 159));
            assert!(matches!(
                &look,
                Look::Seen(Answer { observation: Observation::Readings(rows), label: Some(_), .. })
                    if rows.len() == 1
            ));
            assert!(serial.is_none());
        }
        // A new question does not wait for the pause.
        let (three, third) = session("b", "three")?;
        let (look, serial) = server.ask(three, &third, Ask::Pass, later(start, 101));
        assert!(matches!(look, Look::Asking) && serial.is_some());
        let found = complete_visit(vec![idle(one, 0)?, idle(two, 0)?, idle(three, 0)?], 20)?;
        server.settle(&found, None, later(start, 110));
        // Nothing changed now, so the next pause is longer.
        let found = complete_visit(vec![idle(one, 0)?, idle(two, 0)?, idle(three, 0)?], 80)?;
        server.settle(&found, None, later(start, 200));
        assert!(
            server
                .ask(one, &first, Ask::Pass, later(start, 319))
                .1
                .is_none()
        );
        assert!(
            server
                .ask(one, &first, Ask::Pass, later(start, 320))
                .1
                .is_some()
        );
        let found = complete_visit(vec![idle(one, 70)?], 330)?;
        server.settle(&found, None, later(start, 340));
        assert_eq!(server.not_before, Some(later(start, 400)));
        Ok(())
    }

    #[test]
    fn a_server_which_does_not_answer_is_asked_less_and_never_reads_as_a_state() -> TestResult {
        let start = Instant::now();
        let mut server = Server::default();
        let (one, first) = session("b", "one")?;
        assert!(server.ask(one, &first, Ask::Create, start).1.is_some());
        server.settle(&report(Seen::Unreachable, 0)?, None, later(start, 10));

        let (look, serial) = server.ask(one, &first, Ask::Create, later(start, 20));
        assert_eq!(refusal(&look), Some(AssistantWatchRefusal::NotReachable));
        assert!(serial.is_none());
        let (look, serial) = server.ask(one, &first, Ask::Pass, later(start, 99));
        assert_eq!(observed(&look), Some(&Observation::Unavailable));
        assert!(serial.is_none());
        // Neither may another source of this server shorten the pause.
        let (two, second) = session("b", "two")?;
        assert!(
            server
                .ask(two, &second, Ask::Pass, later(start, 50))
                .1
                .is_none()
        );
        // A person may ask again after a minute.
        let (look, serial) = server.ask(one, &first, Ask::Create, later(start, 71));
        assert!(matches!(look, Look::Asking) && serial.is_some());
        server.settle(&report(Seen::Unreachable, 71)?, None, later(start, 80));
        assert_eq!(server.not_before, Some(later(start, 80 + 180)));
        assert!(
            server
                .ask(one, &first, Ask::Pass, later(start, 259))
                .1
                .is_none()
        );
        assert!(
            server
                .ask(one, &first, Ask::Pass, later(start, 260))
                .1
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn a_connection_which_cannot_be_opened_here_says_nothing_about_the_server() -> TestResult {
        let start = Instant::now();
        let mut server = Server::default();
        let (one, first) = session("b", "one")?;
        // Never called, also if the enrolment changed meanwhile.
        let mut unopened = Report::new(at(0)?);
        unopened.withdraw();
        assert!(unopened.failed() && unopened.rest.is_none());

        assert!(server.ask(one, &first, Ask::Create, start).1.is_some());
        server.settle(&unopened, None, later(start, 10));
        assert_eq!(server.not_before, Some(later(start, 100)));
        let (look, serial) = server.ask(one, &first, Ask::Pass, later(start, 20));
        assert!(matches!(look, Look::Asking) && serial.is_none());
        // A person does not wait for a visit which nobody starts.
        let (look, serial) = server.ask(one, &first, Ask::Create, later(start, 20));
        assert_eq!(refusal(&look), Some(AssistantWatchRefusal::NotReachable));
        assert!(serial.is_none());
        let (look, serial) = server.ask(one, &first, Ask::Create, later(start, 60));
        assert!(matches!(look, Look::Asking) && serial.is_some());

        // A reading from before stays as it is, and the pause still grows.
        let row = row("one", AssistantSessionState::Running, 3)?;
        let found = complete_visit(vec![(one, session_seen(one, &row))], 60)?;
        server.settle(&found, None, later(start, 70));
        for (second, failures) in [(200, 1), (400, 2)] {
            let (_, serial) = server.ask(one, &first, Ask::Pass, later(start, second));
            assert!(serial.is_some());
            server.settle(&unopened, None, later(start, second));
            assert_eq!(server.failures, failures);
            let (look, _) = server.ask(one, &first, Ask::Pass, later(start, second));
            assert!(matches!(
                look,
                Look::Seen(Answer { at: read, observation: Observation::Readings(_), .. })
                    if read == at(60)?
            ));
        }
        let (look, _) = server.ask(one, &first, Ask::Pass, later(start, 671));
        assert!(matches!(look, Look::Asking));
        Ok(())
    }

    #[test]
    fn a_source_is_missing_only_after_two_complete_visits_in_a_row() -> TestResult {
        let start = Instant::now();
        let mut server = Server::default();
        let (one, first) = session("b", "one")?;
        server.ask(one, &first, Ask::Pass, start);
        let mut visit = |seen: Seen, second| -> TestResult<Option<Observation>> {
            let now = later(start, second);
            server.settle(&complete_visit(vec![(one, seen)], 0)?, None, now);
            Ok(observed(&server.ask(one, &first, Ask::Pass, now).0).cloned())
        };
        assert_eq!(visit(Seen::Absent, 10)?, None);
        assert_eq!(
            visit(Seen::Unreachable, 100)?,
            Some(Observation::Unavailable)
        );
        assert_eq!(visit(Seen::Absent, 200)?, None);
        assert_eq!(visit(Seen::Absent, 300)?, Some(Observation::Lost));
        assert_eq!(
            visit(Seen::NotOffered, 400)?,
            Some(Observation::Unavailable)
        );

        for (seen, reason) in [
            (Seen::Absent, AssistantWatchRefusal::NoRight),
            (Seen::NotOffered, AssistantWatchRefusal::NotOffered),
        ] {
            server.settle(
                &complete_visit(vec![(one, seen)], 0)?,
                None,
                later(start, 500),
            );
            let (look, _) = server.ask(one, &first, Ask::Create, later(start, 510));
            assert_eq!(refusal(&look), Some(reason));
        }
        Ok(())
    }

    #[test]
    fn an_old_reading_is_not_used_and_keeps_its_own_time() -> TestResult {
        let start = Instant::now();
        let mut server = Server::default();
        let (one, first) = session("b", "one")?;
        server.ask(one, &first, Ask::Pass, start);
        let row = row("one", AssistantSessionState::Running, 3)?;
        let found = complete_visit(vec![(one, session_seen(one, &row))], 7)?;
        server.settle(&found, None, start);
        for (second, fresh) in [(1, true), (600, true), (601, false)] {
            for ask in [Ask::Pass, Ask::Create] {
                let (look, _) = server.ask(one, &first, ask, later(start, second));
                match look {
                    Look::Seen(answer) if fresh => assert_eq!(answer.at, at(7)?),
                    Look::Asking if !fresh => {}
                    _ => return Err("answer".into()),
                }
            }
        }
        Ok(())
    }

    #[test]
    fn nothing_stays_open_without_a_question() -> TestResult {
        let start = Instant::now();
        let key = |name: &str| Key {
            home: "/home".into(),
            tenant: "tenant".into(),
            user: "user".into(),
            node: name.into(),
        };
        let mut board = BTreeMap::new();
        for name in ["b", "c"] {
            let (one, source) = session(name, "one")?;
            let mut server = Server::default();
            server.ask(one, &source, Ask::Pass, start);
            board.insert(key(name), server);
        }
        assert!(expire(&mut board, later(start, 119)).is_empty());
        let (one, source) = session("c", "one")?;
        let watched = board.get_mut(&key("c")).ok_or("server")?;
        watched.ask(one, &source, Ask::Pass, later(start, 60));
        assert_eq!(expire(&mut board, later(start, 120)).len(), 1);
        assert!(board.contains_key(&key("c")) && board.len() == 1);
        assert_eq!(expire(&mut board, later(start, 180)).len(), 1);
        assert!(board.is_empty());
        Ok(())
    }

    #[test]
    fn equal_ids_on_two_servers_never_meet() -> TestResult {
        let (on_b, _) = session("b", "one")?;
        let (on_c, _) = session("c", "one")?;
        assert_ne!(on_b, on_c);
        let row = row("one", AssistantSessionState::Idle, 0)?;
        assert_ne!(session_seen(on_b, &row), session_seen(on_c, &row));

        let owner = owner()?;
        let b = node("b")?;
        assert!(ours(&assistant("b", "tenant", "user")?, &owner, &b));
        assert!(!ours(&assistant("c", "tenant", "user")?, &owner, &b));
        assert!(!ours(&assistant("b", "other", "user")?, &owner, &b));
        assert!(!ours(&assistant("b", "tenant", "other")?, &owner, &b));
        Ok(())
    }

    #[test]
    fn only_what_can_be_read_there_is_offered() -> TestResult {
        let (own, other) = (node("own")?, node("b")?);
        let refused = |source: AssistantWatchSource| -> TestResult<bool> {
            let look = look(Path::new("/"), &owner()?, &own, &source, Ask::Create);
            Ok(refusal(&look) == Some(AssistantWatchRefusal::NotOffered))
        };
        assert!(refused(AssistantWatchSource::Project {
            node: Some(other.clone()),
            project: "app".into(),
        })?);
        assert!(refused(AssistantWatchSource::Goal {
            node: Some(other.clone()),
            goal: "goal".into(),
        })?);
        assert!(refused(AssistantWatchSource::Node { node: own.clone() })?);
        let (_, there) = session("b", "one")?;
        assert_eq!(elsewhere(&there, &own), Some(&other));
        Ok(())
    }

    #[test]
    fn every_state_there_has_one_meaning_here() -> TestResult {
        use AssistantSessionState as S;
        for (state, expected) in [
            (S::Idle, Condition::Idle),
            (S::Running, Condition::Active),
            (S::WaitingForChild, Condition::Active),
            (S::Queued, Condition::Active),
            (S::WaitingForApproval, Condition::Waiting),
            (S::Interrupted, Condition::Blocked),
            (S::Failed, Condition::Failed),
            (S::Closed, Condition::Ended),
            (S::Unknown, Condition::Stale),
        ] {
            assert_eq!(session_state(state), expected);
        }
        let key = ContentDigest::of(b"job");
        let Seen::Reading { reading, label } = work_seen(key, &work("w-job")?) else {
            return Err("reading".into());
        };
        assert_eq!((reading.key, reading.state), (key, Condition::Waiting));
        assert_eq!((reading.changed_at, reading.revision), (at(5)?, 4));
        assert!(reading.shared.is_none());
        assert_eq!(label.as_deref(), Some("Build"));
        assert_eq!(node_seen(key), node_seen(key));
        Ok(())
    }

    #[test]
    fn a_cut_list_never_proves_that_a_session_is_missing() {
        assert!(complete(0, 0));
        assert!(complete(500, 11));
        assert!(!complete(500, 12));
        assert!(!complete(500, 20));
    }

    #[test]
    fn a_job_is_found_under_the_name_of_its_assistant() -> TestResult {
        let instance = assistant("b", "tenant", "user")?.instance.key;
        let other = assistant("c", "tenant", "user")?.instance.key;
        let job = WorkId::try_from_str("job")?;
        let names = handles(&instance, &job).ok_or("names")?;
        assert_ne!(names[0], names[1]);
        assert!(handles(&other, &job).ok_or("names")? != names);

        let mut report = Report::new(at(0)?);
        let mut missing = vec![
            Missing::new(ContentDigest::of(b"one"), job),
            Missing::new(ContentDigest::of(b"two"), WorkId::try_from_str("two")?),
        ];
        take(
            &mut missing,
            &mut report,
            &[work("w-other")?, work(&names[1])?],
            |job, row| handles(&instance, job).is_some_and(|names| names.contains(&row.work)),
            work_seen,
        );
        assert_eq!(missing.len(), 1);
        assert!(report.found.contains_key(&ContentDigest::of(b"one")));
        // One doubt is enough, and a later clear answer does not remove it.
        for (seen, expected) in [
            (Seen::Absent, Seen::Absent),
            (Seen::NotOffered, Seen::NotOffered),
            (Seen::Unreachable, Seen::Unreachable),
            (Seen::Absent, Seen::Unreachable),
        ] {
            note_all(&mut missing, &seen);
            assert_eq!(missing[0].seen, expected);
        }
        Ok(())
    }

    #[test]
    fn only_a_spoken_refusal_counts_as_one() {
        use RemoteCallErrorKind as Call;
        for (kind, first, call) in [
            (Call::AuthorityDenied, Contact::Refused, Seen::NotOffered),
            (Call::AuthorityRevoked, Contact::Refused, Seen::Unreachable),
            (Call::Transport, Contact::Silent, Seen::Unreachable),
            (Call::Busy, Contact::Answered, Seen::Unreachable),
            (Call::Protocol, Contact::Answered, Seen::Unreachable),
        ] {
            let error = SdkError::RemoteCall(kind);
            assert_eq!((contact(&error), declined(&error)), (first, call));
        }
        let local = SdkError::ForeignSessionSource;
        assert_eq!(contact(&local), Contact::Silent);
    }

    #[test]
    fn an_answering_server_stays_reachable_whatever_follows() -> TestResult {
        let b = node("b")?;
        let there = AssistantWatchSource::Node { node: b.clone() };
        let key = want_key(&b, &there).ok_or("key")?;
        let (one, first) = session("b", "one")?;
        let mut report = Report::new(at(0)?);
        report.call();
        report.answered(&[(key, there), (one, first)]);
        assert_eq!(report.found.get(&key), Some(&node_seen(key)));
        assert_eq!(report.found.get(&one), Some(&Seen::Unreachable));
        assert!(report.rest.is_none());
        // A changed enrolment takes back everything.
        report.withdraw();
        assert!(report.found.is_empty() && report.rest == Some(Seen::Unreachable));
        Ok(())
    }
}
