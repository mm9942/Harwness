//! Optional personal-turn enrichment. One channel, no waiting on the reply path.
//! All hooks are instance-local and trusted. No configured port means no work.
pub(crate) mod planner;
pub(crate) mod metered;
pub(crate) mod profile;
#[cfg(test)]
mod tests;

use std::{future::Future, pin::Pin, sync::{Arc, Weak}, time::Duration};

use harw_core::{
    cancel::{CancelReason, CancelToken},
    state_store::StateStoreResult,
    turn_loop::{PersonalTurnPurpose, TurnControl},
};
use harw_local_host::personal_uia::PersonalForegroundMessage;
use harw_protocol::{Cursor, uia::AssistantThreadId};
use harw_runtime::{
    PersonalUiaBinding, PersonalUiaComposer, personal_data::{PersonalDataSection, PersonalDataSendCheck},
    personal_recall::PersonalRecallCommitGate,
};
use harw_session_host::{AssistantAdmission, HostConnection};
use harw_types::{ContentDigest, ItemId};
use jiff::Timestamp;
use tokio::{sync::oneshot, time::{Instant, timeout_at}};
use zeroize::Zeroizing;

pub(crate) use planner::{Frame, Intent, Read, Source, Trigger};
#[cfg(test)]
use planner::Term;
use super::submission::{ConversationKind, Submission};

const TOTAL: Duration = Duration::from_millis(180);
const PLAN: Duration = Duration::from_millis(100);
const MAX_ITEMS: usize = 3;
const MAX_BYTES: usize = 1536;
const MAX_TOKENS: u32 = 384;
const NAME: &str = "enrichment";

pub(crate) type Work<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode { Off, Local, Assisted }

// Supplied only to the same trusted host that admitted this foreground message.
// Never serialize this type, derive a grant from its digest, or send it to a model.
pub(crate) struct Target<'a> {
    pub connection: &'a Arc<HostConnection>,
    pub admission: &'a AssistantAdmission,
    pub binding: &'a PersonalUiaBinding,
    pub thread: Option<&'a AssistantThreadId>,
    pub head: Cursor,
    pub message_id: &'a ItemId,
    pub message_digest: ContentDigest,
    pub processor: &'a str,
    pub text: &'a str,
    pub trigger: Trigger,
    // True even for text-only messages where a history file authority exists.
    pub file_authority: bool,
}

// A ticket is unique to one binding, source revision vector and compaction epoch.
// Never reconstruct it from a message ID. A new snapshot issues a new ticket.
#[derive(Clone)]
pub(crate) struct Ticket(Arc<()>);
impl Ticket {
    pub(crate) fn fresh() -> Self { Self(Arc::new(())) }
    pub(crate) fn same(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
}

pub(crate) struct Bound {
    pub mode: Mode,
    pub specialist: Option<profile::Selection>,
    pub ticket: Ticket,
    pub frame: Frame,
    pub turn: Arc<dyn Turn>,
}

pub(crate) trait Host: Send + Sync {
    // All try_* calls are nonblocking snapshot operations. No locks that can
    // wait, disk I/O, network, unbounded allocations or provider setup here.
    // None on off/busy/revoked/ambiguous ownership. Freeze exact device, config,
    // message, profile, thread, routes, release and source/compaction revisions.
    // Decline if this mount cannot account for final file/tool decoration or
    // reserve optional work independently of the foreground reply.
    fn try_bind(&self, target: Target<'_>) -> Option<Bound>;
    // Transfer to the existing admitted runtime lane or drop without polling.
    // The lane retains its seat through any non-cancellable underlying work.
    fn try_submit(&self, ticket: &Ticket, work: Work<'static, ()>) -> bool;
}

#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub micro_usd: u64,
    pub deadline: Instant,
}

pub(crate) struct Answer {
    pub body: Zeroizing<Vec<u8>>,
    pub end_turn: bool,
    pub tool_calls: usize,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub micro_usd: u64,
}

// Exactly one use. The owner checks the fully serialized input size and price,
// pins the endpoint, forbids retries/tools/fallback and checks at HTTP admission.
// Drop releases an unused reservation. Possible dispatch stays charged even if
// timeout or cancellation drops this future; settlement belongs to the owner.
pub(crate) trait Reserved: Send {
    fn specialist(&self) -> &profile::Selection;
    fn invoke(self: Box<Self>, stop: CancelToken) -> Work<'static, Option<Answer>>;
}

pub(crate) struct Hit {
    pub source: Source,
    // Non-sensitive, turn-local number resolved by the source owner's citation map.
    pub citation: u16,
    pub excerpt: String,
}

pub(crate) struct Evidence {
    pub ticket: Ticket,
    pub hits: Vec<Hit>,
    pub current: PersonalDataSendCheck,
    pub commit: PersonalRecallCommitGate,
    pub expires_at: Timestamp,
    pub cache_hit: bool,
}

// Dropping this lease discards any unconsumed offer. On first actual use the
// runtime separately owns the checks through all sends, streaming and append.
pub(crate) trait OfferLease: Send {}

// This is a stage report, never evidence that a provider saw the data.
// Observer implementations must be nonwaiting and aggregate locally only.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage { NoData, Late, Offered }
pub(crate) type Take = Box<dyn FnOnce(&Ticket) -> Option<PersonalDataSection> + Send>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolState { Unknown, Active, VerifiedIdle }

fn eligible(turn: &dyn Turn, ticket: &Ticket) -> bool {
    turn.current(ticket) && turn.tool_state(ticket) == ToolState::VerifiedIdle
}

pub(crate) trait Turn: Send + Sync {
    fn metrics_permitted(&self, _ticket: &Ticket) -> bool { false }
    fn record(&self, _ticket: &Ticket, _stage: Stage, _latency_bucket: u8) {}
    // Lock-free snapshot check, including when called inside the writer gate.
    // Each source owner must still fence the exact grants through append.
    fn current(&self, ticket: &Ticket) -> bool;
    // Same nonblocking snapshot contract, including under the writer gate.
    // A missing offer is insufficient. Require an affirmative owner check of
    // tool selection health, pending confirmations and effective authority.
    fn tool_state(&self, _ticket: &Ticket) -> ToolState { ToolState::Unknown }
    // Use the existing owner's revocation fence through the entire nested
    // callback, including any waits for source, persona and recall gates.
    // Never re-enter sender admission or re-acquire shared source locks.
    // A mount without a compatible fence must refuse try_bind.
    fn with_grants(&self, ticket: &Ticket, specialist: Option<&profile::Selection>,
        action: &mut dyn FnMut() -> StateStoreResult<()>) -> StateStoreResult<()>;
    // One strictly metered reservation against the owner's existing ledger.
    // None if busy, unpriced, unmetered or the released data or route changed.
    fn reserve<'a>(&'a self, ticket: &'a Ticket, specialist: &'a profile::Selection,
        system: &'static str, input: &'a str,
        limits: Limits, stop: CancelToken) -> Work<'a, Option<Box<dyn Reserved>>>;
    // Literal indices into this ticket's immutable dictionary. Only the exact
    // authorized Retrieval adapter may resolve them. No raw tools or effects.
    fn search<'a>(&'a self, ticket: &'a Ticket, read: &'a Read, limit: usize,
        deadline: Instant, stop: CancelToken) -> Work<'a, Option<Evidence>>;
    // Optional Context Graph slot ONLY. Never append to the compulsory sections.
    // Must atomically recheck ticket, activation, mandatory selections, final
    // rendered bytes/tokens, window and full audience before using this offer.
    // Registration must precede queue admission and cannot poll the receiver.
    // Take exactly once at the base request's final fit point, before dispatch.
    fn try_arm(&self, ticket: &Ticket, take: Take, max_bytes: usize,
        max_tokens: u32) -> Option<Box<dyn OfferLease>>;
}

struct Stop(CancelToken);
impl Drop for Stop {
    fn drop(&mut self) { self.0.cancel(CancelReason::Budget); }
}

pub(super) fn has_capacity(existing: &[PersonalDataSection]) -> bool {
    existing.len() < TurnControl::MAX_PERSONAL_DATA_SECTIONS
        && !existing.iter().any(|s| s.name == NAME)
}

// Cancels a queued or racing read even if the host retains the callback.
// Keep the turn alive without creating a strong turn -> callback -> turn cycle.
pub(super) struct Armed {
    _stop: Stop,
    _lease: Box<dyn OfferLease>,
    _turn: Arc<dyn Turn>,
}

struct Pending {
    rx: oneshot::Receiver<Option<PersonalDataSection>>,
    turn: Weak<dyn Turn>,
    specialist: Option<profile::Selection>,
    ticket: Ticket,
    foreground: CancelToken,
    stop: Stop,
    start: Instant,
    deadline: Instant,
    expires: Timestamp,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn begin(
    submission: &Submission, composer: &PersonalUiaComposer,
    connection: &Arc<HostConnection>, admission: &AssistantAdmission,
    id: &ItemId, message: &PersonalForegroundMessage, parent: &CancelToken, file_authority: bool,
) -> Option<Armed> {
    let host = submission.enrichment.as_ref()?;
    let binding = composer.binding();
    if parent.is_cancelled() || message.purpose != PersonalTurnPurpose::Converse
        || message.expected_head.live != 0 || admission.instance() != &binding.instance
        || binding.config_revision != submission.record.config_revision
        || admission.expires_at() <= Timestamp::now()
        || !matches!((&submission.kind, &submission.thread),
            (ConversationKind::Canonical, None) | (ConversationKind::Thread, Some(_)))
    { return None; }
    let start = Instant::now();
    let trigger = planner::trigger(&message.text)?;
    let bound = host.try_bind(Target {
        connection, admission, binding, thread: submission.thread.as_ref(),
        head: message.expected_head, message_id: id,
        message_digest: ContentDigest::of(message.text.as_bytes()),
        processor: composer.recall_processor_route()?, text: &message.text, trigger, file_authority,
    })?;
    if trigger == Trigger::FollowUp && !bound.specialist.as_ref()
        .is_some_and(|s| s.identity().config_revision == binding.config_revision)
    { return None; }
    start_read(host.as_ref(), bound, trigger, parent, start, admission.expires_at())
}

fn start_read(host: &dyn Host, bound: Bound, trigger: Trigger, parent: &CancelToken,
    start: Instant, expires: Timestamp) -> Option<Armed> {
    let deadline = start + TOTAL;
    if bound.mode == Mode::Off || !bound.frame.valid() || parent.is_cancelled()
        || Instant::now() >= deadline || Timestamp::now() >= expires
        || (trigger == Trigger::FollowUp && (bound.mode != Mode::Assisted
            || !bound.specialist.as_ref().is_some_and(|s| s.covers(&bound.ticket))))
        || !eligible(bound.turn.as_ref(), &bound.ticket)
    { return None; }
    let (tx, rx) = oneshot::channel();
    let stop = Stop(parent.child());
    let worker_stop = Stop(stop.0.child());
    let pending = Pending {
        rx, turn: Arc::downgrade(&bound.turn), ticket: bound.ticket.clone(),
        specialist: if trigger == Trigger::FollowUp { bound.specialist.clone() } else { None },
        foreground: parent.clone(), stop: Stop(stop.0.clone()), start, deadline, expires,
    };
    let turn = Arc::clone(&bound.turn);
    let ticket = bound.ticket.clone();
    let lease = turn.try_arm(&ticket, Box::new(move |key| pending.take(key)),
        MAX_BYTES, MAX_TOKENS)?;
    if stop.0.is_cancelled() || Instant::now() >= deadline || Timestamp::now() >= expires
        || !eligible(turn.as_ref(), &ticket) { return None; }
    let work = Box::pin(async move {
        let guard = worker_stop;
        let result = tokio::select! {
            biased;
            _ = guard.0.cancelled() => None,
            result = timeout_at(deadline, read(&bound, trigger, start, expires, &guard.0)) =>
                result.ok().flatten(),
        };
        let _ = tx.send(result);
    });
    if !host.try_submit(&ticket, work) { return None; }
    Some(Armed { _stop: stop, _lease: lease, _turn: turn })
}

async fn read(bound: &Bound, trigger: Trigger, start: Instant, expires: Timestamp,
    stop: &CancelToken) -> Option<PersonalDataSection> {
    let deadline = start + TOTAL;
    let live = || !stop.is_cancelled() && Instant::now() < deadline
        && Timestamp::now() < expires && eligible(bound.turn.as_ref(), &bound.ticket)
        && (trigger != Trigger::FollowUp
            || bound.specialist.as_ref().is_some_and(|s| s.covers(&bound.ticket)));
    if !live() { return None; }
    let plan = match trigger {
        Trigger::Direct(intent) => bound.frame.direct(intent)?,
        Trigger::FollowUp => {
            if bound.mode != Mode::Assisted { return None; }
            let specialist = bound.specialist.as_ref()?;
            let packet = bound.frame.packet()?;
            let limits = Limits {
                input_tokens: 512, output_tokens: 96, micro_usd: 100, deadline: start + PLAN,
            };
            let planning = Stop(stop.child());
            let can_plan = || live() && Instant::now() < limits.deadline;
            if !can_plan() { return None; }
            let call = timeout_at(limits.deadline, bound.turn.reserve(
                &bound.ticket, specialist, planner::SYSTEM, &packet.input, limits, planning.0.clone(),
            )).await.ok()??;
            if !can_plan() || !call.specialist().same(specialist) { return None; }
            let answer = timeout_at(limits.deadline, call.invoke(planning.0.clone())).await.ok()??;
            if !can_plan() || !answer.end_turn || answer.tool_calls != 0
                || answer.input_tokens > limits.input_tokens || answer.output_tokens > limits.output_tokens
                || answer.input_tokens == 0 || answer.output_tokens == 0
                || answer.micro_usd > limits.micro_usd
            { return None; }
            packet.parse(&bound.frame, &answer.body)?
        }
    };
    if !live() { return None; }
    let found = bound.turn.search(&bound.ticket, &plan, MAX_ITEMS, deadline, stop.clone()).await?;
    if !live() || !found.ticket.same(&bound.ticket) || found.expires_at <= Timestamp::now()
        || !(1..=MAX_ITEMS).contains(&found.hits.len()) { return None; }
    let mut rows = Vec::new();
    for (i, hit) in found.hits.iter().enumerate() {
        if !plan.sources.contains(&hit.source) || hit.citation == 0
            || found.hits[..i].iter().any(|h| h.citation == hit.citation)
            || hit.excerpt.len() > 448 || hit.excerpt.trim().is_empty()
        { return None; }
        rows.push((hit.citation, hit.source, hit.excerpt.as_str()));
    }
    let body = serde_json::to_string(&rows).ok()?;
    if body.len() > MAX_BYTES || !live() { return None; }
    Some(PersonalDataSection {
        name: NAME, body, current: found.current, commit: found.commit,
        expires_at: expires.min(found.expires_at),
    })
}

// Post-handoff guard. The prefetch child is stopped on take, so the parent
// cancellation token and the disclosure expiry govern actual use. Capture the
// owner only *after* the receiver has been removed from its optional slot.
struct Disclosure {
    turn: Arc<dyn Turn>,
    ticket: Ticket,
    specialist: Option<profile::Selection>,
    foreground: CancelToken,
    until: Timestamp,
}

impl Disclosure {
    // Must be lock-free under the source/writer gate. No file, network, or
    // blocking data.current() checks are allowed inside this snapshot test.
    fn live(&self) -> bool {
        !self.foreground.is_cancelled() && eligible(self.turn.as_ref(), &self.ticket)
            && self.specialist.as_ref().is_none_or(|s| s.covers(&self.ticket))
            && !self.foreground.is_cancelled() && Timestamp::now() < self.until
    }

    fn wrap(self, mut data: PersonalDataSection) -> PersonalDataSection {
        let guard = Arc::new(self);
        let send = Arc::clone(&guard);
        let source_current = data.current;
        let source_commit = data.commit;
        data.current = Arc::new(move || send.live() && source_current() && send.live());
        data.commit = Arc::new(move |append| {
            if !guard.live() { return Err(disclosure_denied()); }
            guard.turn.with_grants(&guard.ticket, guard.specialist.as_ref(), &mut || {
                if !guard.live() { return Err(disclosure_denied()); }
                source_commit(&mut || {
                    if !guard.live() { return Err(disclosure_denied()); }
                    append()
                })
            })
        });
        data
    }
}

fn disclosure_denied() -> harw_core::state_store::StateStoreError {
    harw_session_store::SessionStoreError::Io(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "personal enrichment disclosure is no longer available",
    )).into()
}

impl Pending {
    fn take(mut self, key: &Ticket) -> Option<PersonalDataSection> {
        if !key.same(&self.ticket) || self.stop.0.is_cancelled()
            || Timestamp::now() >= self.expires { return None; }
        let turn = self.turn.upgrade()?;
        if !eligible(turn.as_ref(), key) || self.specialist.as_ref().is_some_and(|s| !s.covers(key)) {
            return None;
        }
        let (stage, candidate) = match self.rx.try_recv() {
            Ok(Some(data)) if Instant::now() < self.deadline
                && Timestamp::now() < data.expires_at => (Stage::Offered, Some(data)),
            Err(oneshot::error::TryRecvError::Empty) => (Stage::Late, None),
            _ if Instant::now() >= self.deadline => (Stage::Late, None),
            _ => (Stage::NoData, None),
        };
        if turn.metrics_permitted(key) && eligible(turn.as_ref(), key) && !self.stop.0.is_cancelled() {
            let ms = self.start.elapsed().as_millis();
            let bucket = [25, 50, 100, 180, 500, 1500, 5000].partition_point(|v| *v <= ms);
            // Recheck consent atomically in the owner's aggregate update.
            turn.record(key, stage, bucket as u8);
        }
        let data = candidate?;
        if !eligible(turn.as_ref(), key) || self.stop.0.is_cancelled()
            || self.specialist.as_ref().is_some_and(|s| !s.covers(key))
            || Instant::now() >= self.deadline || Timestamp::now() >= data.expires_at
        { return None; }
        let guard = Disclosure {
            turn, ticket: self.ticket, specialist: self.specialist,
            foreground: self.foreground, until: data.expires_at,
        };
        Some(guard.wrap(data))
    }
}
