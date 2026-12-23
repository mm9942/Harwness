//! Live view, stop and ordered queue of each mounted personal conversation.
//! Everything here stays in memory. Reply text is provisional and never
//! reaches a log or a file, only the committed history has authority.

use std::{
    collections::{HashMap, VecDeque},
    num::{NonZeroU16, NonZeroU64},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
    task::Poll,
    time::Duration,
};

use harw_core::{
    ModelStreamEvent, StreamSink,
    cancel::{CancelReason, CancelToken},
    turn_loop::{PersonalTurnContext, PersonalTurnPurpose},
};
use harw_protocol::{
    PortError, PortFuture,
    uia::{
        AssistantAttachmentRefusal, AssistantCapability, AssistantEffectiveTurn,
        AssistantInstanceKey, AssistantInstanceRef, AssistantLiveAction, AssistantLiveCursor,
        AssistantLiveEnd, AssistantLiveEvent, AssistantLiveFrame, AssistantLiveReply,
        AssistantLiveRequest, AssistantLiveResult, AssistantLiveStreamId, AssistantProviderError,
        AssistantQueueChoice, AssistantQueuedMessage, AssistantStopOutcome, AssistantSubmitOutcome,
        AssistantSubmitV2Outcome, AssistantSubmitV2Request, AssistantThreadId,
        AssistantTurnPurpose, AssistantTurnRestriction, AssistantUsedTool, AssistantUsedToolKind,
        AssistantUsedToolOutcome, AssistantWithdrawOutcome, MAX_ASSISTANT_LIVE_BATCH_EVENTS,
        MAX_ASSISTANT_LIVE_BATCH_TEXT_BYTES, MAX_ASSISTANT_LIVE_BUFFER_BYTES,
        MAX_ASSISTANT_LIVE_DELTA_BYTES, MAX_ASSISTANT_LIVE_QUEUE,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantConversationVisit, AssistantHistoryPage, AssistantHistoryRequest,
    AssistantHistoryRole, AssistantHistoryV2Details, AssistantHistoryV2Provider,
    AssistantHistoryV2Query, AssistantHistoryV2Read, AssistantSubmitHorizon,
    AssistantSubmitV2Provider, AssistantTurnLiveProvider, HostConnection, HostError,
    canonical_persistent_uia_user_message_id,
    index::DENIED_PROJECT_MEMORY,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use harw_session_store::session_part;
use harw_types::{ContentDigest, ItemId, SessionId, ThreadId};
use tokio::{sync::watch, time::Instant};

use super::{
    FleetSubmissions,
    submission::{Message, Submission},
};
use crate::{
    personal_uia_chat_settings::TurnDefaults,
    personal_uia_chat_tools::used,
    personal_uia_intents::discusses,
    personal_uia_project::{ProjectAccess, ProjectConversation, SharedProjects},
    personal_uia_provision::{STORE, open_private},
    personal_uia_threads,
    profile_index::HOSTED_TRANSCRIPTS,
};

/// Ended turns a reader can still catch up on.
const MAX_ENDED: usize = 16;
/// Below the time the client waits for its queued message.
const MAX_QUEUE_WAIT: Duration = Duration::from_secs(15 * 60);
const RECHECK: Duration = Duration::from_secs(5);
const SHORT_WAIT: Duration = Duration::from_millis(10);
const BUSY_WAIT: Duration = Duration::from_millis(100);
/// Bounds a commit under contended authority to about one second.
const COMMIT_ATTEMPTS: usize = 100;
/// The authority to show text ends shortly before the turn itself.
const SHOW_RETRY: Duration = Duration::from_millis(50);
const STOP_WAIT: Duration = Duration::from_secs(10);

/// Blocking check that must hold before text of a turn is shown.
type SendCheck = Arc<dyn Fn() -> bool + Send + Sync>;
type OpenReply = Arc<dyn Fn(SendCheck) -> StreamSink + Send + Sync>;
/// The stored ID a request ID has when the asking device sent it.
type Identify = dyn Fn(&str) -> Option<ItemId> + Send + Sync;

/// One request with the device that sent it. The message ID binds instance,
/// device, node and key, so only this ID is ever compared.
#[derive(Clone)]
pub(super) struct Owner {
    message: ItemId,
    request_id: String,
}

impl Owner {
    pub(super) fn new(
        instance: &AssistantInstanceKey,
        connection: &HostConnection,
        request_id: &str,
    ) -> Result<Self, PortError> {
        Ok(Self {
            message: message_id(instance, connection, request_id)
                .ok_or_else(|| PortError::Protocol("invalid personal UIA message ID".into()))?,
            request_id: request_id.to_owned(),
        })
    }
}

fn message_id(
    instance: &AssistantInstanceKey,
    connection: &HostConnection,
    request_id: &str,
) -> Option<ItemId> {
    let request_id = ItemId::try_from_str(request_id).ok()?;
    canonical_persistent_uia_user_message_id(instance, connection.identity(), &request_id).ok()
}

/// How a turn ended. All but `RefreshRequired` are certain.
#[derive(Clone)]
pub(super) enum TurnEnd {
    Committed {
        user_message: ItemId,
        assistant_message: ItemId,
    },
    Stopped {
        user_message: Option<ItemId>,
    },
    Failed {
        user_message: Option<ItemId>,
        error: AssistantProviderError,
    },
    RefreshRequired,
}

impl TurnEnd {
    fn frame(&self, turn: NonZeroU64) -> AssistantLiveFrame {
        let reason = match self {
            Self::Committed {
                user_message,
                assistant_message,
            } => {
                return AssistantLiveFrame::Committed {
                    turn,
                    user_message: user_message.clone(),
                    assistant_message: assistant_message.clone(),
                };
            }
            Self::Stopped { .. } => AssistantLiveEnd::Stopped,
            Self::Failed { error, .. } => AssistantLiveEnd::Failed {
                error: error.clone(),
            },
            Self::RefreshRequired => AssistantLiveEnd::RefreshRequired,
        };
        AssistantLiveFrame::Ended { turn, reason }
    }

    fn stop_outcome(&self) -> AssistantStopOutcome {
        match self {
            Self::Stopped { .. } => AssistantStopOutcome::StoppedBeforeCommit,
            Self::Committed {
                user_message,
                assistant_message,
            } => AssistantStopOutcome::AlreadyCommitted {
                user_message: user_message.clone(),
                assistant_message: assistant_message.clone(),
            },
            Self::Failed { .. } | Self::RefreshRequired => AssistantStopOutcome::Unknown,
        }
    }

    /// The answer of the first submit version, which cannot name a failure.
    /// After a stop, `RefreshRequired` promises that no reply was committed.
    /// An uncertain end must not confirm it.
    pub(super) fn first_version(
        self,
        cancelled: bool,
    ) -> Result<AssistantSubmitOutcome, PortError> {
        match self {
            Self::Committed {
                user_message,
                assistant_message,
            } => Ok(AssistantSubmitOutcome::Completed {
                user_message,
                assistant_message,
            }),
            Self::Stopped { .. } | Self::Failed { .. } => {
                Ok(AssistantSubmitOutcome::RefreshRequired)
            }
            Self::RefreshRequired if cancelled => Err(PortError::Transport(
                "personal UIA turn outcome is uncertain".into(),
            )),
            Self::RefreshRequired => Ok(AssistantSubmitOutcome::RefreshRequired),
        }
    }
}

/// The turn that is being written. Its text up to byte offset `e` ends at the
/// stream position `started + e`, so no delta needs a record of its own.
struct Running {
    turn: NonZeroU64,
    started: NonZeroU64,
    owner: Owner,
    cancel: CancelToken,
    /// The last part of the text, at most the size of the buffer.
    text: String,
    /// All text bytes so far, including those cut from the buffer.
    total: u32,
    /// The text may no longer be shown. Only the end of the turn follows.
    withheld: bool,
    /// Present from the first model call on.
    current: Option<SendCheck>,
}

impl Running {
    fn at(&self, offset: u32) -> NonZeroU64 {
        self.started.saturating_add(u64::from(offset))
    }

    /// Offset of the first byte that is still kept.
    fn base(&self) -> u32 {
        self.total
            .saturating_sub(u32::try_from(self.text.len()).unwrap_or(u32::MAX))
    }

    fn withhold(&mut self) {
        self.withheld = true;
        self.text = String::new();
    }

    fn append(&mut self, text: &str) -> bool {
        if text.is_empty() || self.withheld || self.current.is_none() {
            return false;
        }
        let Some(total) = u32::try_from(text.len())
            .ok()
            .and_then(|len| self.total.checked_add(len))
        else {
            self.withhold();
            return false;
        };
        self.total = total;
        self.text.push_str(text);
        let excess = self
            .text
            .len()
            .saturating_sub(MAX_ASSISTANT_LIVE_BUFFER_BYTES);
        if excess > 0 {
            // Cut a quarter at once, so that not every delta moves the text.
            let mut cut = excess.max(MAX_ASSISTANT_LIVE_BUFFER_BYTES / 4);
            while !self.text.is_char_boundary(cut) {
                cut += 1;
            }
            self.text.drain(..cut);
        }
        true
    }
}

/// A finished turn without any of its text.
struct Ended {
    turn: NonZeroU64,
    started: NonZeroU64,
    at: NonZeroU64,
    owner: Owner,
    end: TurnEnd,
}

struct Waiting {
    ticket: u64,
    owner: Owner,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Withdrawn.
    Gone,
    Behind,
    /// Next, but a check of the previous turn may still hold its writer.
    Checking,
    Next,
}

enum Found {
    Running(NonZeroU64, CancelToken),
    Waiting,
    Ended(AssistantStopOutcome),
    Unknown,
}

/// Frames of one reply within its limits.
#[derive(Default)]
struct Frames {
    events: Vec<AssistantLiveEvent>,
    text: usize,
}

impl Frames {
    fn push(&mut self, sequence: NonZeroU64, frame: AssistantLiveFrame) -> bool {
        let text = match &frame {
            AssistantLiveFrame::Delta { text, .. } => text.len(),
            AssistantLiveFrame::Ended {
                reason: AssistantLiveEnd::Failed { error },
                ..
            } => error.message.as_deref().map_or(0, str::len),
            _ => 0,
        };
        if self.events.len() >= MAX_ASSISTANT_LIVE_BATCH_EVENTS
            || self.text + text > MAX_ASSISTANT_LIVE_BATCH_TEXT_BYTES
        {
            return false;
        }
        self.text += text;
        self.events.push(AssistantLiveEvent { sequence, frame });
        true
    }

    fn room(&self) -> usize {
        MAX_ASSISTANT_LIVE_BATCH_TEXT_BYTES
            .saturating_sub(self.text)
            .min(MAX_ASSISTANT_LIVE_DELTA_BYTES)
    }
}

/// The next frames of a reader. With reply text also the turn and the check
/// that must hold before they leave.
type Batch = (Vec<AssistantLiveEvent>, Option<(NonZeroU64, SendCheck)>);

struct State {
    stream: AssistantLiveStreamId,
    /// Position after the last ended turn.
    last: NonZeroU64,
    /// Everything before this position is forgotten.
    floor: NonZeroU64,
    next_turn: NonZeroU64,
    next_ticket: u64,
    running: Option<Running>,
    ended: VecDeque<Ended>,
    waiting: VecDeque<Waiting>,
    /// Shared with every running check of the reply text.
    checks: Arc<()>,
}

impl State {
    fn position(&self) -> NonZeroU64 {
        self.running
            .as_ref()
            .map_or(self.last, |running| running.at(running.total))
    }

    fn start(&mut self, owner: Owner, cancel: &CancelToken) -> NonZeroU64 {
        let turn = self.next_turn;
        self.next_turn = turn.saturating_add(1);
        self.running = Some(Running {
            turn,
            started: self.last.saturating_add(1),
            owner,
            cancel: cancel.clone(),
            text: String::new(),
            total: 0,
            withheld: false,
            current: None,
        });
        turn
    }

    fn running(&mut self, turn: NonZeroU64) -> Option<&mut Running> {
        self.running.as_mut().filter(|running| running.turn == turn)
    }

    /// Returns the ended turn, whose check has to be dropped without the lock.
    fn finish(&mut self, turn: NonZeroU64, end: TurnEnd) -> Option<Running> {
        let running = self.running.take_if(|running| running.turn == turn)?;
        let at = running.at(running.total).saturating_add(1);
        self.last = at;
        self.ended.push_back(Ended {
            turn,
            started: running.started,
            at,
            owner: running.owner.clone(),
            end,
        });
        if self.ended.len() > MAX_ENDED
            && let Some(oldest) = self.ended.pop_front()
        {
            self.floor = oldest.at;
        }
        Some(running)
    }

    fn known(&self, message: &ItemId) -> bool {
        !matches!(self.find(message), Found::Unknown)
    }

    fn find(&self, message: &ItemId) -> Found {
        if let Some(running) = &self.running
            && &running.owner.message == message
        {
            return Found::Running(running.turn, running.cancel.clone());
        }
        if self
            .waiting
            .iter()
            .any(|waiting| &waiting.owner.message == message)
        {
            return Found::Waiting;
        }
        self.ended
            .iter()
            .rev()
            .find(|ended| &ended.owner.message == message)
            .map_or(Found::Unknown, |ended| {
                Found::Ended(ended.end.stop_outcome())
            })
    }

    fn place(&self, ticket: u64) -> Place {
        match self
            .waiting
            .iter()
            .position(|waiting| waiting.ticket == ticket)
        {
            None => Place::Gone,
            Some(0) if self.running.is_none() => {
                if Arc::strong_count(&self.checks) == 1 {
                    Place::Next
                } else {
                    Place::Checking
                }
            }
            Some(_) => Place::Behind,
        }
    }

    /// `None` if the reader has to load the history first.
    fn batch(&self, after: AssistantLiveCursor, identify: &Identify) -> Option<Batch> {
        let seen = after.sequence;
        if after.stream != self.stream || seen < self.floor || seen > self.position() {
            return None;
        }
        let mut frames = Frames::default();
        let started = |turn, owner: &Owner| AssistantLiveFrame::Started {
            turn,
            request_id: (identify(&owner.request_id).as_ref() == Some(&owner.message))
                .then(|| owner.request_id.clone()),
        };
        for ended in self.ended.iter().filter(|ended| ended.at > seen) {
            if (ended.started > seen
                && !frames.push(ended.started, started(ended.turn, &ended.owner)))
                || !frames.push(ended.at, ended.end.frame(ended.turn))
            {
                return Some((frames.events, None));
            }
        }
        let Some(running) = &self.running else {
            return Some((frames.events, None));
        };
        let turn = running.turn;
        let mut offset = 0;
        if running.started > seen {
            if !frames.push(running.started, started(turn, &running.owner)) {
                return Some((frames.events, None));
            }
        } else {
            offset = u32::try_from(seen.get() - running.started.get()).ok()?;
        }
        let Some(current) = running
            .current
            .as_ref()
            .filter(|_| !running.withheld && offset < running.total)
        else {
            return Some((frames.events, None));
        };
        let base = running.base();
        if offset < base {
            let gap = AssistantLiveFrame::Gap {
                turn,
                resume_offset: base,
            };
            if !frames.push(running.at(base), gap) {
                return Some((frames.events, None));
            }
            offset = base;
        }
        let mut rest = running.text.get(usize::try_from(offset - base).ok()?..)?;
        let mut check = None;
        while !rest.is_empty() {
            let mut cut = frames.room().min(rest.len());
            while !rest.is_char_boundary(cut) {
                cut -= 1;
            }
            let (text, later) = rest.split_at(cut);
            let next = offset.checked_add(u32::try_from(cut).ok()?)?;
            let delta = AssistantLiveFrame::Delta {
                turn,
                offset,
                text: text.to_owned(),
            };
            if text.is_empty() || !frames.push(running.at(next), delta) {
                break;
            }
            check = Some((turn, Arc::clone(current)));
            (offset, rest) = (next, later);
        }
        Some((frames.events, check))
    }
}

/// The live state of one mounted conversation. It outlives a replaced model
/// route. The mutex is a leaf: it is never held over a call to the host, a
/// check, a cancellation or an await.
pub(super) struct Conversation {
    state: Mutex<State>,
    changed: watch::Sender<u64>,
    /// The named threads of the canonical conversation, by their session. An
    /// entry needs a listed thread with a reserved session, so the limit of the
    /// list bounds them. A thread has none of its own.
    threads: Mutex<HashMap<SessionId, Arc<ThreadRuntime>>>,
}

/// One named thread: its own live view and queue, and the submission for its
/// own transcript.
struct ThreadRuntime {
    live: Arc<Conversation>,
    /// Valid only together with exactly the canonical submission it was
    /// derived from, so a new route or approval also reaches the thread.
    submission: Mutex<Option<(Weak<Submission>, Arc<Submission>)>>,
}

impl ThreadRuntime {
    fn new() -> Result<Self, HostError> {
        Ok(Self {
            live: Arc::new(Conversation::new()?),
            submission: Mutex::default(),
        })
    }

    fn cached(&self, parent: &Arc<Submission>) -> Option<Arc<Submission>> {
        let cached = self
            .submission
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (source, submission) = cached.as_ref()?;
        source
            .upgrade()
            .is_some_and(|source| Arc::ptr_eq(&source, parent))
            .then(|| Arc::clone(submission))
    }

    fn keep(&self, parent: &Arc<Submission>, submission: &Arc<Submission>) {
        *self
            .submission
            .lock()
            .unwrap_or_else(PoisonError::into_inner) =
            Some((Arc::downgrade(parent), Arc::clone(submission)));
    }
}

impl Conversation {
    pub(super) fn new() -> Result<Self, HostError> {
        let mut nonce = [0; 32];
        getrandom::fill(&mut nonce)
            .map_err(|_| HostError::Storage("personal UIA live view is unavailable".into()))?;
        Ok(Self {
            state: Mutex::new(State {
                stream: AssistantLiveStreamId::from_opaque_digest(ContentDigest::of(&nonce)),
                last: NonZeroU64::MIN,
                floor: NonZeroU64::MIN,
                next_turn: NonZeroU64::MIN,
                next_ticket: 0,
                running: None,
                ended: VecDeque::new(),
                waiting: VecDeque::new(),
                checks: Arc::new(()),
            }),
            changed: watch::Sender::new(0),
            threads: Mutex::default(),
        })
    }

    /// The runtime of one thread. The caller has confirmed that the thread is
    /// listed and that its session is reserved.
    fn thread(&self, session: &SessionId) -> Result<Arc<ThreadRuntime>, HostError> {
        let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(runtime) = threads.get(session) {
            return Ok(Arc::clone(runtime));
        }
        let runtime = Arc::new(ThreadRuntime::new()?);
        threads.insert(session.clone(), Arc::clone(&runtime));
        Ok(runtime)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn bump(&self) {
        self.changed
            .send_modify(|version| *version = version.wrapping_add(1));
    }

    /// Start a message for the current head. `None` while a turn runs or
    /// another message waits.
    pub(super) fn begin(self: &Arc<Self>, owner: Owner, cancel: &CancelToken) -> Option<Turn> {
        let number = {
            let mut state = self.lock();
            if state.running.is_some() || !state.waiting.is_empty() {
                return None;
            }
            state.start(owner, cancel)
        };
        Some(self.turn(number))
    }

    fn turn(self: &Arc<Self>, number: NonZeroU64) -> Turn {
        self.bump();
        Turn {
            conversation: Arc::clone(self),
            number,
        }
    }

    fn enqueue(self: &Arc<Self>, owner: Owner) -> Enqueued {
        let mut state = self.lock();
        if state.known(&owner.message) {
            return Enqueued::Duplicate;
        }
        if state.waiting.len() >= MAX_ASSISTANT_LIVE_QUEUE {
            return Enqueued::Full;
        }
        let number = state.next_ticket;
        state.next_ticket = number.wrapping_add(1);
        state.waiting.push_back(Waiting {
            ticket: number,
            owner,
        });
        Enqueued::Accepted(Ticket {
            conversation: Arc::clone(self),
            number,
        })
    }

    fn append(&self, turn: NonZeroU64, text: &str) {
        let appended = self
            .lock()
            .running(turn)
            .is_some_and(|running| running.append(text));
        if appended {
            self.bump();
        }
    }

    fn finish(&self, turn: NonZeroU64, end: TurnEnd) {
        let finished = self.lock().finish(turn, end);
        if finished.is_some() {
            self.bump();
        }
    }

    /// Where a new reader starts: before the running turn, if there is one.
    fn origin(&self) -> AssistantLiveCursor {
        let state = self.lock();
        AssistantLiveCursor {
            stream: state.stream,
            sequence: state.last,
        }
    }

    /// The next frames after a cursor. Waits for news up to `wait`.
    async fn next(
        &self,
        after: AssistantLiveCursor,
        wait: Duration,
        identify: &Identify,
    ) -> AssistantLiveResult {
        let deadline = Instant::now() + wait;
        let mut changed = self.changed.subscribe();
        loop {
            drop(changed.borrow_and_update());
            let batch = self.lock().batch(after, identify);
            let Some((events, check)) = batch else {
                return AssistantLiveResult::UseHistory;
            };
            if let Some((turn, check)) = check
                && !self.may_show(turn, &check).await
            {
                // The turn has ended or lost its text, so build it again.
                continue;
            }
            if let Some(last) = events.last() {
                return AssistantLiveResult::Frames {
                    cursor: AssistantLiveCursor {
                        stream: after.stream,
                        sequence: last.sequence,
                    },
                    events,
                };
            }
            if !matches!(
                tokio::time::timeout_at(deadline, changed.changed()).await,
                Ok(Ok(()))
            ) {
                return AssistantLiveResult::Frames {
                    cursor: after,
                    events,
                };
            }
        }
    }

    /// Check the sender and all disclosures of a turn before its text leaves.
    /// A failed check ends the view of this text, never the turn.
    async fn may_show(&self, turn: NonZeroU64, check: &SendCheck) -> bool {
        if self.checked(check).await {
            return true;
        }
        tokio::time::sleep(SHOW_RETRY).await;
        if self.checked(check).await {
            return true;
        }
        if let Some(running) = self.lock().running(turn) {
            running.withhold();
        }
        false
    }

    async fn checked(&self, check: &SendCheck) -> bool {
        // The check briefly holds the writer. The next message waits for that.
        let held = Arc::clone(&self.lock().checks);
        let check = Arc::clone(check);
        tokio::task::spawn_blocking(move || {
            let current = check();
            drop(held);
            current
        })
        .await
        .unwrap_or(false)
    }

    fn queue(&self, identify: &Identify) -> AssistantLiveResult {
        let state = self.lock();
        let waiting = state
            .waiting
            .iter()
            .enumerate()
            .filter(|(_, waiting)| {
                identify(&waiting.owner.request_id).as_ref() == Some(&waiting.owner.message)
            })
            .filter_map(|(index, waiting)| {
                Some(AssistantQueuedMessage {
                    request_id: waiting.owner.request_id.clone(),
                    position: NonZeroU16::new(u16::try_from(index + 1).ok()?)?,
                })
            })
            .collect();
        AssistantLiveResult::Queue {
            running: state.running.is_some(),
            waiting,
        }
    }

    /// Cancel the token that came in with the submission. There is no other.
    fn request_stop(&self, message: &ItemId) -> Found {
        let found = self.lock().find(message);
        if let Found::Running(_, cancel) = &found {
            cancel.cancel(CancelReason::User);
        }
        found
    }

    async fn stop_outcome(&self, turn: NonZeroU64) -> AssistantStopOutcome {
        let deadline = Instant::now() + STOP_WAIT;
        let mut changed = self.changed.subscribe();
        loop {
            drop(changed.borrow_and_update());
            {
                let mut state = self.lock();
                if state.running(turn).is_none() {
                    return state
                        .ended
                        .iter()
                        .find(|ended| ended.turn == turn)
                        .map_or(AssistantStopOutcome::Unknown, |ended| {
                            ended.end.stop_outcome()
                        });
                }
            }
            if !matches!(
                tokio::time::timeout_at(deadline, changed.changed()).await,
                Ok(Ok(()))
            ) {
                return AssistantStopOutcome::Unknown;
            }
        }
    }

    fn withdraw(&self, message: &ItemId) -> AssistantWithdrawOutcome {
        let outcome = {
            let mut state = self.lock();
            match state.find(message) {
                Found::Waiting => {
                    state
                        .waiting
                        .retain(|waiting| &waiting.owner.message != message);
                    AssistantWithdrawOutcome::Withdrawn
                }
                Found::Running(..) | Found::Ended(_) => AssistantWithdrawOutcome::AlreadyStarted,
                Found::Unknown => AssistantWithdrawOutcome::Unknown,
            }
        };
        if outcome == AssistantWithdrawOutcome::Withdrawn {
            self.bump();
        }
        outcome
    }
}

/// The one running turn of a conversation. Dropped without an end, its
/// outcome is uncertain.
pub(super) struct Turn {
    conversation: Arc<Conversation>,
    number: NonZeroU64,
}

impl Turn {
    /// Receives the text of each model call. It never waits for a reader and
    /// ignores everything after the end of this turn.
    pub(super) fn opener(&self) -> OpenReply {
        let conversation = Arc::clone(&self.conversation);
        let turn = self.number;
        Arc::new(move |check| {
            if let Some(running) = conversation.lock().running(turn) {
                running.current = Some(check);
            }
            let conversation = Arc::clone(&conversation);
            StreamSink::new(move |event| {
                if let ModelStreamEvent::TextDelta(text) = event {
                    conversation.append(turn, &text);
                }
            })
        })
    }

    pub(super) fn finish(self, end: TurnEnd) {
        self.conversation.finish(self.number, end);
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        // Without effect after `finish`.
        self.conversation
            .finish(self.number, TurnEnd::RefreshRequired);
    }
}

enum Enqueued {
    Accepted(Ticket),
    Full,
    Duplicate,
}

/// The place of one queued message. Dropping it leaves the queue.
struct Ticket {
    conversation: Arc<Conversation>,
    number: u64,
}

impl Ticket {
    /// Wait until this message is next and nothing runs. `None` if it left
    /// the queue before its turn started.
    async fn wait(
        self,
        connection: &HostConnection,
        admission: &AssistantAdmission,
        cancel: &CancelToken,
    ) -> Result<Option<Turn>, PortError> {
        self.wait_while(cancel, || connection.revalidate_persistent_uia(admission))
            .await
            .map_err(Into::into)
    }

    /// `current` confirms the sender now and then, and before the start.
    async fn wait_while<F: Future<Output = Result<(), HostError>>>(
        self,
        cancel: &CancelToken,
        current: impl Fn() -> F,
    ) -> Result<Option<Turn>, HostError> {
        let deadline = Instant::now() + MAX_QUEUE_WAIT;
        let mut confirmed = Instant::now();
        let mut changed = self.conversation.changed.subscribe();
        loop {
            drop(changed.borrow_and_update());
            if cancel.is_cancelled() || Instant::now() >= deadline {
                return Ok(None);
            }
            let place = self.conversation.lock().place(self.number);
            if place == Place::Gone {
                return Ok(None);
            }
            let mut pause = if place == Place::Behind {
                RECHECK
            } else {
                SHORT_WAIT
            };
            if place == Place::Next || confirmed.elapsed() >= RECHECK {
                match current().await {
                    Ok(()) => {
                        confirmed = Instant::now();
                        if let Some(turn) = self.start(cancel) {
                            return Ok(Some(turn));
                        }
                    }
                    Err(HostError::Busy(_)) => pause = BUSY_WAIT,
                    Err(error) => return Err(error),
                }
            }
            tokio::select! {
                _ = changed.changed() => {}
                () = cancel.cancelled() => {}
                () = tokio::time::sleep(pause) => {}
            }
        }
    }

    fn start(&self, cancel: &CancelToken) -> Option<Turn> {
        let number = {
            let mut state = self.conversation.lock();
            if state.place(self.number) != Place::Next {
                return None;
            }
            let owner = state.waiting.pop_front()?.owner;
            state.start(owner, cancel)
        };
        Some(self.conversation.turn(number))
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let left = {
            let mut state = self.conversation.lock();
            let before = state.waiting.len();
            state
                .waiting
                .retain(|waiting| waiting.ticket != self.number);
            state.waiting.len() != before
        };
        if left {
            self.conversation.bump();
        }
    }
}

/// Run one short change under the complete current authority of the call.
async fn while_current<T: Send + 'static>(
    visit: &AssistantConversationVisit,
    change: impl Fn() -> T + Clone + Send + 'static,
) -> Result<T, PortError> {
    for _ in 0..COMMIT_ATTEMPTS {
        let (visit, change) = (visit.clone(), change.clone());
        let changed = tokio::task::spawn_blocking(move || {
            let mut changed = None;
            let released = visit.while_current(&mut || {
                changed = Some(change());
                Ok(())
            })?;
            Ok::<_, PortError>(match released {
                Poll::Ready(()) => changed,
                Poll::Pending => None,
            })
        })
        .await
        .map_err(|_| PortError::Transport("personal UIA live view stopped".into()))??;
        if let Some(changed) = changed {
            return Ok(changed);
        }
        tokio::time::sleep(SHORT_WAIT).await;
    }
    Err(PortError::Busy("personal UIA live view is busy".into()))
}

async fn stop(
    conversation: &Arc<Conversation>,
    visit: &AssistantConversationVisit,
    message: ItemId,
) -> Result<AssistantStopOutcome, PortError> {
    let target = Arc::clone(conversation);
    let found = while_current(visit, move || target.request_stop(&message)).await?;
    Ok(match found {
        Found::Running(turn, _) => conversation.stop_outcome(turn).await,
        Found::Waiting => AssistantStopOutcome::NotRunning,
        Found::Ended(outcome) => outcome,
        Found::Unknown => AssistantStopOutcome::Unknown,
    })
}

/// Purposes this composer supports. All others are neither applied nor claimed.
const fn supported_purpose(purpose: AssistantTurnPurpose) -> Option<PersonalTurnPurpose> {
    match purpose {
        AssistantTurnPurpose::Converse => Some(PersonalTurnPurpose::Converse),
        AssistantTurnPurpose::Explain => Some(PersonalTurnPurpose::Explain),
        AssistantTurnPurpose::ExploreIdea => Some(PersonalTurnPurpose::ExploreIdea),
        AssistantTurnPurpose::Draft => Some(PersonalTurnPurpose::Draft),
        AssistantTurnPurpose::Plan => Some(PersonalTurnPurpose::Plan),
        AssistantTurnPurpose::Research
        | AssistantTurnPurpose::Recall
        | AssistantTurnPurpose::Execute
        | AssistantTurnPurpose::FollowUp
        | AssistantTurnPurpose::Reflect
        | AssistantTurnPurpose::Report
        // Only the text of the message opens a setup question.
        | AssistantTurnPurpose::Setup => None,
    }
}

fn first_word(text: &str) -> &str {
    text.split_once(char::is_whitespace)
        .map_or(text, |(word, _)| word)
}

fn names_purpose(text: &str) -> bool {
    first_word(text) == "/persona" || names_recall(text) || asks_setup(text)
}

fn asks_setup(text: &str) -> bool {
    crate::personal_uia_persona::setup_question(text).is_some()
}

/// Whether a message opens with a directive that names general memories.
pub(super) fn names_recall(text: &str) -> bool {
    matches!(
        first_word(text),
        "/recall" | "/recall+persona" | "/recall-spaces" | "/recall-spaces+persona"
    )
}

/// Guidance for one message. `primary` alone binds the approvals. Clients write
/// `/recall-spaces` themselves for attached memories, so a requested purpose
/// goes along there. A setup question is named only to a peer that knows it.
/// Every other directive speaks for itself. If the owner writes that this
/// message is only for discussion, it has the narrowest restriction, in every
/// conversation and in both versions, also after a wait in the queue.
pub(super) fn turn_context(
    text: &str,
    primary: PersonalTurnPurpose,
    requested: &[AssistantTurnPurpose],
    defaults: TurnDefaults,
    restriction: Option<AssistantTurnRestriction>,
) -> PersonalTurnContext {
    let asked: &[AssistantTurnPurpose] = if first_word(text) == "/recall-spaces" || asks_setup(text)
    {
        requested
    } else if names_purpose(text) {
        &[]
    } else if requested.is_empty() {
        defaults.purpose.as_slice()
    } else {
        requested
    };
    let limit = if discusses(text) {
        Some(AssistantTurnRestriction::DiscussOnly)
    } else {
        restriction
    };
    PersonalTurnContext::resolve(primary, asked, defaults.restricted(limit))
}

/// A message that opens with a disclosure directive carries its purpose
/// itself. The approval of that disclosure is bound to it, so a requested
/// purpose would refuse the whole message. An invalid one is refused as in
/// the first version. The stored default counts only when the message names no
/// purpose at all.
pub(super) fn selected_purpose(
    text: &str,
    requested: &[AssistantTurnPurpose],
    stored: Option<AssistantTurnPurpose>,
) -> Option<PersonalTurnPurpose> {
    if names_purpose(text) {
        return crate::personal_uia_persona::checked_purpose(text);
    }
    Some(
        requested
            .iter()
            .chain(stored.iter().filter(|_| requested.is_empty()))
            .find_map(|purpose| supported_purpose(*purpose))
            .unwrap_or(PersonalTurnPurpose::Converse),
    )
}

/// Nothing was sent or stored yet, so contention may be waited out.
async fn advance(
    connection: &HostConnection,
    horizon: &AssistantSubmitHorizon,
) -> Result<AssistantSubmitHorizon, HostError> {
    for _ in 0..COMMIT_ATTEMPTS {
        match connection
            .advance_persistent_uia_submit_horizon(horizon)
            .await
        {
            Err(HostError::Busy(_)) => tokio::time::sleep(SHORT_WAIT).await,
            result => return result,
        }
    }
    Err(HostError::Busy("personal UIA history busy".into()))
}

/// Serves the second conversation version for all mounted instances. A named
/// thread has its own transcript, live view and queue, and so has the
/// conversation in a project with its own memory. An unknown thread is not found
/// and never answered from the canonical conversation.
pub(super) struct Provider {
    pub(super) routes: Arc<FleetSubmissions>,
}

/// A thread which the instance lists or a project conversation, with its
/// reserved session.
struct Thread {
    id: AssistantThreadId,
    runtime: Arc<ThreadRuntime>,
    session: SessionId,
    archived: bool,
    /// As it was resolved for this request. `None` for a named thread.
    project: Option<Arc<ProjectConversation>>,
}

impl Thread {
    /// `None` if there is no composer for this thread now. Nothing was sent
    /// then.
    async fn submission(
        &self,
        parent: Arc<Submission>,
        instance: &AssistantInstanceRef,
    ) -> Option<Arc<Submission>> {
        if let Some(cached) = self.runtime.cached(&parent)
            && cached.serves(self.project.as_deref())
        {
            return Some(cached);
        }
        let (source, instance, session) =
            (Arc::clone(&parent), instance.clone(), self.session.clone());
        let id = self.id.clone();
        let project = self.project.clone();
        let submission = tokio::task::spawn_blocking(move || match project {
            Some(project) => source.for_project(&instance, project),
            None => source.for_thread(&instance, &id, &session),
        })
        .await
        .ok()?
        .ok()
        .map(Arc::new)?;
        self.runtime.keep(&parent, &submission);
        Some(submission)
    }
}

/// Nothing was sent or stored yet, so contention may be waited out.
async fn reserve(
    connection: &HostConnection,
    admission: &AssistantAdmission,
    thread: &ThreadId,
) -> Result<SessionId, HostError> {
    for _ in 0..COMMIT_ATTEMPTS {
        match connection
            .ensure_persistent_uia_thread(admission, thread)
            .await
        {
            Err(HostError::Busy(_)) => tokio::time::sleep(SHORT_WAIT).await,
            result => return result,
        }
    }
    Err(HostError::Busy("personal UIA thread busy".into()))
}

/// The conversation of a project for this member, as it is now. A deleted memory
/// has none for a turn. Blocking.
fn resolve_project(
    routes: &FleetSubmissions,
    admission: &AssistantAdmission,
    thread: &AssistantThreadId,
    access: ProjectAccess,
) -> Result<ProjectConversation, HostError> {
    let instance = admission.instance();
    let record = match routes.get(instance) {
        Some(submission) => submission.record.clone(),
        // The history stays readable without a mounted model route.
        None => recorded(routes, instance)?,
    };
    SharedProjects::current(&routes.home, &routes.remote_dir)?
        .ok_or(HostError::NotFound)?
        .visit(&record, admission.member())
        .resolve(thread, access)
}

fn recorded(
    routes: &FleetSubmissions,
    instance: &AssistantInstanceRef,
) -> Result<PersonalUiaRecord, HostError> {
    let catalog = PersonalUiaCatalog::open(&routes.remote_dir.join(STORE).join("catalog"))?;
    let home = routes.home.clone();
    catalog.install_custody_guard(move |record| {
        crate::personal_uia_lifecycle::hosted_here(&home, record)
    })?;
    catalog
        .read_for_coordinator(instance)?
        .ok_or(HostError::NotFound)
}

/// Whether `session` certainly has no project with its own memory. Only then is
/// it the canonical conversation or a named thread. Blocking.
pub(super) fn is_ordinary(
    remote_dir: &Path,
    key: &AssistantInstanceKey,
    session: &SessionId,
) -> Result<bool, HostError> {
    let remote = open_private(remote_dir)?;
    let instance = super::load_profile(&remote)?
        .slot(key)
        .ok_or(HostError::NotFound)?
        .relative_root(key)?;
    let transcripts = remote_dir
        .join(STORE)
        .join(instance)
        .join(HOSTED_TRANSCRIPTS);
    let part = session_part(&transcripts, session)
        .map_err(|_| HostError::Storage("conversation cannot be verified".into()))?;
    Ok(part.is_none())
}

/// None for a source that an older client cannot read.
fn wire_tool(used: used::Used) -> Option<AssistantUsedTool> {
    Some(AssistantUsedTool {
        tool: match used.tool {
            used::UsedTool::Peer => AssistantUsedToolKind::Peer,
            used::UsedTool::Investigation => AssistantUsedToolKind::Investigation,
            used::UsedTool::Status => AssistantUsedToolKind::Status,
            used::UsedTool::Sessions => AssistantUsedToolKind::Sessions,
            used::UsedTool::Web => AssistantUsedToolKind::Web,
            used::UsedTool::Work => AssistantUsedToolKind::Work,
            used::UsedTool::Proposals => AssistantUsedToolKind::Proposals,
            used::UsedTool::HostFiles | used::UsedTool::HostCommands => return None,
        },
        outcome: match used.outcome {
            used::UsedOutcome::Done => AssistantUsedToolOutcome::Done,
            used::UsedOutcome::Refused => AssistantUsedToolOutcome::Refused,
            used::UsedOutcome::Unknown => AssistantUsedToolOutcome::Unknown,
        },
    })
}

impl Provider {
    /// Names the tools of each reply of this page. Without a readable row the
    /// field stays absent: unknown, never "no tool".
    async fn name_tools(
        &self,
        page: &AssistantHistoryPage,
        details: &mut [AssistantHistoryV2Details],
    ) {
        let (Some(slot), Some(published)) = (
            self.routes.slots.get(&page.instance),
            self.routes.get(&page.instance),
        ) else {
            return;
        };
        let directory = Arc::clone(&slot.instance_state);
        let record = published.record.clone();
        let replies: Vec<ItemId> = page
            .messages
            .iter()
            .map(|message| message.id.clone())
            .collect();
        let read =
            tokio::task::spawn_blocking(move || used::recorded(&directory, &record, &replies))
                .await;
        let Ok(Ok(rows)) = read else {
            tracing::warn!("personal_uia.used_tools_unreadable");
            return;
        };
        for ((detail, message), row) in details.iter_mut().zip(&page.messages).zip(rows) {
            if message.role == AssistantHistoryRole::Assistant {
                detail.tools = row.and_then(|row| row.into_iter().map(wire_tool).collect());
            }
        }
    }

    /// Whether the thread is archived. `None` is a thread that is not listed.
    async fn archived(
        &self,
        instance: &AssistantInstanceRef,
        thread: &ThreadId,
    ) -> Result<Option<bool>, PortError> {
        let slot = self.routes.slots.get(instance).ok_or(PortError::Revoked)?;
        let directory = Arc::clone(&slot.instance_state);
        let (key, thread) = (instance.key.clone(), thread.clone());
        tokio::task::spawn_blocking(move || personal_uia_threads::find(&directory, &key, &thread))
            .await
            .ok()
            .and_then(Result::ok)
            .map(|found| found.map(|found| found.archived))
            .ok_or_else(|| PortError::Transport("personal UIA threads are unavailable".into()))
    }

    /// The conversation behind the thread ID of a project. `None` is the ID of
    /// a named thread. A project is never looked up in their list.
    async fn project(
        &self,
        admission: &AssistantAdmission,
        id: &ThreadId,
        access: ProjectAccess,
    ) -> Result<Option<Arc<ProjectConversation>>, PortError> {
        let thread = AssistantThreadId::parse(id.as_str()).ok();
        let Some(thread) = thread.filter(|thread| thread.project_part().is_some()) else {
            return Ok(None);
        };
        let (routes, admission) = (Arc::clone(&self.routes), admission.clone());
        let resolved = tokio::task::spawn_blocking(move || {
            resolve_project(&routes, &admission, &thread, access)
        })
        .await
        .map_err(|_| PortError::Denied(DENIED_PROJECT_MEMORY.into()))?;
        Ok(Some(Arc::new(resolved?)))
    }

    /// Refuse to continue a conversation of a project as an ordinary one, also
    /// if that cannot be verified.
    async fn require_ordinary(
        &self,
        instance: &AssistantInstanceRef,
        session: &SessionId,
    ) -> Result<(), PortError> {
        let (routes, key) = (Arc::clone(&self.routes), instance.key.clone());
        let session = session.clone();
        let checked =
            tokio::task::spawn_blocking(move || is_ordinary(&routes.remote_dir, &key, &session))
                .await;
        matches!(checked, Ok(Ok(true)))
            .then_some(())
            .ok_or_else(|| PortError::Denied(DENIED_PROJECT_MEMORY.into()))
    }

    /// Only a thread in the sealed list of this admitted instance, or its
    /// opened conversation in a project, gets a session and a runtime.
    async fn thread(
        &self,
        connection: &HostConnection,
        admission: &AssistantAdmission,
        id: &ThreadId,
        access: ProjectAccess,
    ) -> Result<Thread, PortError> {
        let instance = admission.instance();
        let named = AssistantThreadId::parse(id.as_str()).map_err(|_| PortError::NotFound)?;
        let project = self.project(admission, id, access).await?;
        let archived = match &project {
            Some(_) => false,
            None => self
                .archived(instance, id)
                .await?
                .ok_or(PortError::NotFound)?,
        };
        let session = reserve(connection, admission, id).await?;
        match &project {
            Some(project)
                if project.session != session || project.thread.as_str() != id.as_str() =>
            {
                return Err(PortError::Revoked);
            }
            Some(_) => {}
            None => self.require_ordinary(instance, &session).await?,
        }
        let runtime = self
            .routes
            .conversation(instance)
            .ok_or(PortError::Revoked)?
            .thread(&session)?;
        Ok(Thread {
            id: named,
            runtime,
            session,
            archived,
            project,
        })
    }
}

impl AssistantTurnLiveProvider for Provider {
    fn live(
        &self,
        visit: AssistantConversationVisit,
        request: AssistantLiveRequest,
    ) -> PortFuture<'_, AssistantLiveReply> {
        Box::pin(async move {
            let instance = visit.admission().instance().clone();
            let conversation = match &request.thread_id {
                Some(id) => {
                    let thread = self
                        .thread(
                            visit.connection(),
                            visit.admission(),
                            id,
                            ProjectAccess::Read,
                        )
                        .await?;
                    Arc::clone(&thread.runtime.live)
                }
                None => self
                    .routes
                    .conversation(&instance)
                    .ok_or(PortError::Revoked)?,
            };
            let key = instance.key.clone();
            let connection = Arc::clone(visit.connection());
            let identify = move |request_id: &str| message_id(&key, &connection, request_id);
            let result = match request.action {
                AssistantLiveAction::Next {
                    after: Some(after),
                    wait_ms,
                } => {
                    let wait = Duration::from_millis(u64::from(wait_ms));
                    conversation.next(after, wait, &identify).await
                }
                AssistantLiveAction::Next { after: None, .. } => {
                    // Take the position first. A commit in between is then
                    // repeated by the next call and never lost.
                    let cursor = conversation.origin();
                    let page = visit
                        .connection()
                        .read_persistent_uia_thread_history(
                            AssistantHistoryRequest {
                                instance_id: request.instance_id,
                                config_revision: request.config_revision,
                                before: None,
                                limit: NonZeroU16::MIN,
                            },
                            request.thread_id.as_ref(),
                        )
                        .await?;
                    let head = page.messages.last().map(|message| message.id.clone());
                    AssistantLiveResult::Frames {
                        cursor,
                        events: vec![AssistantLiveEvent {
                            sequence: cursor.sequence,
                            frame: AssistantLiveFrame::Snapshot { head },
                        }],
                    }
                }
                AssistantLiveAction::Queue => conversation.queue(&identify),
                AssistantLiveAction::Stop { request_id } => {
                    let outcome = match identify(&request_id) {
                        Some(message) => stop(&conversation, &visit, message).await?,
                        None => AssistantStopOutcome::Unknown,
                    };
                    AssistantLiveResult::Stop {
                        request_id,
                        outcome,
                    }
                }
                AssistantLiveAction::Withdraw { request_id } => {
                    let outcome = match identify(&request_id) {
                        Some(message) => {
                            let target = Arc::clone(&conversation);
                            while_current(&visit, move || target.withdraw(&message)).await?
                        }
                        None => AssistantWithdrawOutcome::Unknown,
                    };
                    AssistantLiveResult::Withdraw {
                        request_id,
                        outcome,
                    }
                }
            };
            Ok(AssistantLiveReply {
                instance,
                config_revision: request.config_revision,
                thread_id: request.thread_id,
                result,
            })
        })
    }
}

impl AssistantHistoryV2Provider for Provider {
    fn read(
        &self,
        connection: Arc<HostConnection>,
        request: AssistantHistoryV2Query,
    ) -> PortFuture<'_, AssistantHistoryV2Read> {
        Box::pin(async move {
            if let Some(thread) = &request.thread_id {
                let admission = connection
                    .admit_persistent_uia(
                        request.instance_id.clone(),
                        AssistantCapability::ReadConversation,
                    )
                    .await?;
                self.thread(&connection, &admission, thread, ProjectAccess::Read)
                    .await?;
            }
            let page = connection
                .read_persistent_uia_thread_history(
                    AssistantHistoryRequest {
                        instance_id: request.instance_id,
                        config_revision: request.config_revision,
                        before: request.before,
                        limit: request.limit,
                    },
                    request.thread_id.as_ref(),
                )
                .await?;
            // The transcript does not record the purposes of a turn, so they
            // stay unknown. A thread has no files.
            let files = self
                .routes
                .files(&page.instance)
                .filter(|_| request.thread_id.is_none());
            let mut details: Vec<AssistantHistoryV2Details> = match files {
                Some(store) => {
                    store
                        .details(
                            page.messages
                                .iter()
                                .map(|message| message.id.clone())
                                .collect(),
                        )
                        .await?
                }
                None => page
                    .messages
                    .iter()
                    .map(|_| AssistantHistoryV2Details::default())
                    .collect(),
            };
            self.name_tools(&page, &mut details).await;
            Ok(AssistantHistoryV2Read { page, details })
        })
    }
}

impl AssistantSubmitV2Provider for Provider {
    fn submit(
        &self,
        connection: Arc<HostConnection>,
        horizon: AssistantSubmitHorizon,
        request: AssistantSubmitV2Request,
        cancel: CancelToken,
    ) -> PortFuture<'_, AssistantSubmitV2Outcome> {
        Box::pin(async move {
            let instance = horizon.instance().clone();
            // The proof is for the conversation that the owner saw.
            if instance.key.instance_id != request.instance_id
                || !horizon.selects_thread(request.thread_id.as_ref())
            {
                return Err(PortError::Revoked);
            }
            // The file store decides by the canonical transcript what is still
            // in use, so it takes nothing for a thread.
            if request.thread_id.is_some() && !request.attachments.is_empty() {
                return Ok(AssistantSubmitV2Outcome::AttachmentRefused {
                    attachment: None,
                    reason: AssistantAttachmentRefusal::Unavailable,
                });
            }
            // An early answer. The model at the start of the turn decides again.
            if !request.attachments.is_empty() {
                let Some(selected) = self.routes.get(&instance) else {
                    return Ok(AssistantSubmitV2Outcome::RefreshRequired);
                };
                if let Err(refused) = selected
                    .check_files(&connection, &request.attachments)
                    .await?
                {
                    return Ok(AssistantSubmitV2Outcome::AttachmentRefused {
                        attachment: refused.attachment,
                        reason: refused.reason,
                    });
                }
            }
            let admission = connection
                .admit_persistent_uia(request.instance_id, AssistantCapability::SendMessage)
                .await?;
            if admission.instance() != &instance {
                return Err(PortError::Revoked);
            }
            let purpose = selected_purpose(&request.text, &request.purposes, None)
                .ok_or_else(|| PortError::Protocol("invalid personal UIA purpose".into()))?;
            let mut thread = match &request.thread_id {
                Some(id) => Some(
                    self.thread(&connection, &admission, id, ProjectAccess::Turn)
                        .await?,
                ),
                None => {
                    // Without a route the message is refused below.
                    if let Some(canonical) = self.routes.get(&instance) {
                        self.require_ordinary(&instance, &canonical.record.canonical_session)
                            .await?;
                    }
                    None
                }
            };
            let conversation = match &thread {
                // An archived thread stays readable and takes no message.
                Some(thread) if thread.archived => {
                    return Ok(AssistantSubmitV2Outcome::RefreshRequired);
                }
                Some(thread) => Arc::clone(&thread.runtime.live),
                None => self
                    .routes
                    .conversation(&instance)
                    .ok_or(PortError::Revoked)?,
            };
            let owner = Owner::new(&instance.key, &connection, &request.request_id)?;
            let (turn, horizon) = match request.queue {
                AssistantQueueChoice::CurrentHead => match conversation.begin(owner, &cancel) {
                    Some(turn) => (turn, horizon),
                    None => return Ok(AssistantSubmitV2Outcome::RefreshRequired),
                },
                AssistantQueueChoice::Queue => {
                    let ticket = match conversation.enqueue(owner) {
                        Enqueued::Accepted(ticket) => ticket,
                        Enqueued::Full => return Ok(AssistantSubmitV2Outcome::QueueFull),
                        Enqueued::Duplicate => {
                            return Ok(AssistantSubmitV2Outcome::RefreshRequired);
                        }
                    };
                    let Some(turn) = ticket.wait(&connection, &admission, &cancel).await? else {
                        return Ok(AssistantSubmitV2Outcome::Withdrawn);
                    };
                    // The thread may have been archived while the message
                    // waited, or the memory of the project changed. Nothing was
                    // sent yet, so that is certain.
                    if let (Some(id), Some(thread)) = (&request.thread_id, &mut thread) {
                        let current = match &thread.project {
                            None => matches!(self.archived(&instance, id).await, Ok(Some(false))),
                            Some(_) => {
                                let fresh = self.project(&admission, id, ProjectAccess::Turn).await;
                                thread.project = fresh.ok().flatten();
                                thread
                                    .project
                                    .as_ref()
                                    .is_some_and(|fresh| fresh.session == thread.session)
                            }
                        };
                        if !current {
                            return Ok(AssistantSubmitV2Outcome::RefreshRequired);
                        }
                    }
                    let horizon = advance(&connection, &horizon).await?;
                    (turn, horizon)
                }
            };
            // The model route may have been replaced while the message waited.
            let selected = match (self.routes.get(&instance), &thread) {
                (Some(parent), Some(thread)) => thread.submission(parent, &instance).await,
                (canonical, _) => canonical,
            };
            let Some(submission) = selected else {
                return Ok(AssistantSubmitV2Outcome::RefreshRequired);
            };
            let files = match submission
                .open_files(
                    &connection,
                    &admission,
                    &request.request_id,
                    &request.attachments,
                )
                .await?
            {
                Ok(files) => files,
                Err(refused) => {
                    return Ok(AssistantSubmitV2Outcome::AttachmentRefused {
                        attachment: refused.attachment,
                        reason: refused.reason,
                    });
                }
            };
            // Read here, so a queued message uses the settings at its start.
            let defaults = submission.turn_defaults().await?;
            let purpose = selected_purpose(&request.text, &request.purposes, defaults.purpose)
                .unwrap_or(purpose);
            let context = turn_context(
                &request.text,
                purpose,
                &request.purposes,
                defaults,
                request.restriction,
            );
            let applied = AssistantEffectiveTurn {
                purposes: context.purposes().to_vec(),
                restriction: context.restriction(),
            };
            // A restricted message gets no tools, teaches nothing and starts no
            // follow-up.
            let message = Message {
                request_id: request.request_id,
                text: request.text,
                config_revision: request.config_revision,
                purpose,
                context,
            };
            let project = thread.and_then(|thread| thread.project);
            let end = Box::pin(submission.compose_with_files(
                connection, admission, horizon, turn, message, files, project, cancel,
            ))
            .await?;
            Ok(match end {
                TurnEnd::Committed {
                    user_message,
                    assistant_message,
                } => AssistantSubmitV2Outcome::Completed {
                    user_message,
                    assistant_message,
                    turn: applied,
                },
                TurnEnd::Stopped { user_message } => {
                    AssistantSubmitV2Outcome::Stopped { user_message }
                }
                TurnEnd::Failed {
                    user_message,
                    error,
                } => AssistantSubmitV2Outcome::Failed {
                    user_message,
                    error,
                },
                TurnEnd::RefreshRequired => AssistantSubmitV2Outcome::RefreshRequired,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn mine(request_id: &str) -> Option<ItemId> {
        Some(ItemId::from_str(format!("mine-{request_id}")))
    }

    fn stranger(request_id: &str) -> Option<ItemId> {
        Some(ItemId::from_str(format!("other-{request_id}")))
    }

    fn owner(request_id: &str) -> Owner {
        Owner {
            message: ItemId::from_str(format!("mine-{request_id}")),
            request_id: request_id.to_owned(),
        }
    }

    fn conversation() -> TestResult<Arc<Conversation>> {
        Ok(Arc::new(
            Conversation::new().map_err(|_| "live view unavailable")?,
        ))
    }

    fn begin(conversation: &Arc<Conversation>, request_id: &str) -> TestResult<Turn> {
        Ok(conversation
            .begin(owner(request_id), &CancelToken::new())
            .ok_or("a turn is running")?)
    }

    fn enqueue(conversation: &Arc<Conversation>, request_id: &str) -> TestResult<Ticket> {
        match conversation.enqueue(owner(request_id)) {
            Enqueued::Accepted(ticket) => Ok(ticket),
            Enqueued::Full => Err("full".into()),
            Enqueued::Duplicate => Err("duplicate".into()),
        }
    }

    fn write(turn: &Turn, current: bool, parts: &[&str]) {
        let sink = turn.opener()(Arc::new(move || current));
        for part in parts {
            sink.emit(ModelStreamEvent::ReasoningDelta("hidden".to_owned()));
            sink.emit(ModelStreamEvent::TextDelta((*part).to_owned()));
        }
    }

    fn committed() -> TurnEnd {
        TurnEnd::Committed {
            user_message: ItemId::from_str("user-1"),
            assistant_message: ItemId::from_str("assistant-1"),
        }
    }

    /// Check one result with the strict rules of the wire.
    fn checked_frames(
        after: AssistantLiveCursor,
        result: AssistantLiveResult,
    ) -> TestResult<(Vec<AssistantLiveFrame>, AssistantLiveCursor)> {
        let request = AssistantLiveRequest {
            instance_id: serde_json::from_value(json!("assistant-1"))?,
            config_revision: NonZeroU64::MIN,
            thread_id: None,
            action: AssistantLiveAction::Next {
                after: Some(after),
                wait_ms: 0,
            },
        };
        let reply = AssistantLiveReply {
            instance: serde_json::from_value(json!({
                "key": {
                    "scope": {"issuer": "hub", "issuer_key_fingerprint": vec![1u8; 32],
                              "tenant": "tenant", "user_id": "member"},
                    "instance_id": "assistant-1"
                },
                "coordinator": {"node": "host", "key_fingerprint": vec![2u8; 32], "epoch": 1}
            }))?,
            config_revision: NonZeroU64::MIN,
            thread_id: None,
            result,
        };
        reply
            .validate_for(&request)
            .map_err(|_| "invalid live reply")?;
        match reply.result {
            AssistantLiveResult::Frames { cursor, events } => Ok((
                events.into_iter().map(|event| event.frame).collect(),
                cursor,
            )),
            _ => Err("no frames".into()),
        }
    }

    fn read_as(
        conversation: &Conversation,
        after: AssistantLiveCursor,
        identify: &Identify,
    ) -> TestResult<(Vec<AssistantLiveFrame>, AssistantLiveCursor)> {
        let batch = conversation.lock().batch(after, identify);
        let (events, _) = batch.ok_or("use the history")?;
        let cursor = events.last().map_or(after, |last| AssistantLiveCursor {
            stream: after.stream,
            sequence: last.sequence,
        });
        checked_frames(after, AssistantLiveResult::Frames { cursor, events })
    }

    fn read(
        conversation: &Conversation,
        after: AssistantLiveCursor,
    ) -> TestResult<(Vec<AssistantLiveFrame>, AssistantLiveCursor)> {
        read_as(conversation, after, &mine)
    }

    fn text(frames: &[AssistantLiveFrame]) -> String {
        frames
            .iter()
            .filter_map(|frame| match frame {
                AssistantLiveFrame::Delta { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn uses_history(conversation: &Conversation, after: AssistantLiveCursor) -> bool {
        conversation.lock().batch(after, &mine).is_none()
    }

    #[test]
    fn a_reply_is_followed_from_its_start_to_the_commit() -> TestResult {
        let conversation = conversation()?;
        let start = conversation.origin();
        let turn = begin(&conversation, "request-1")?;
        // A reader that starts now still sees the whole turn.
        assert!(conversation.origin() == start);
        let (frames, after) = read(&conversation, start)?;
        assert!(matches!(
            frames.as_slice(),
            [AssistantLiveFrame::Started { request_id: Some(id), .. }] if id == "request-1"
        ));
        write(&turn, true, &["Grüße", " an", " alle"]);
        let (frames, after) = read(&conversation, after)?;
        assert_eq!(text(&frames), "Grüße an alle");
        assert!(read(&conversation, after)?.0.is_empty());
        write(&turn, true, &["!"]);
        let (frames, after) = read(&conversation, after)?;
        assert!(matches!(
            frames.as_slice(),
            [AssistantLiveFrame::Delta { offset: 15, text, .. }] if text == "!"
        ));
        turn.finish(committed());
        let (frames, after) = read(&conversation, after)?;
        assert!(matches!(
            frames.as_slice(),
            [AssistantLiveFrame::Committed { .. }]
        ));
        assert!(conversation.origin() == after);
        // The finished turn keeps none of its text.
        assert!(matches!(
            read(&conversation, start)?.0.as_slice(),
            [
                AssistantLiveFrame::Started { .. },
                AssistantLiveFrame::Committed { .. }
            ]
        ));
        Ok(())
    }

    #[test]
    fn a_reader_only_continues_at_a_known_position() -> TestResult {
        let conversation = conversation()?;
        let start = conversation.origin();
        let turn = begin(&conversation, "request-1")?;
        write(&turn, true, &["aü"]);
        let at = |offset: u64| AssistantLiveCursor {
            sequence: start.sequence.saturating_add(1 + offset),
            ..start
        };
        assert_eq!(text(&read(&conversation, at(1))?.0), "ü");
        // Inside the character, and ahead of the stream.
        assert!(uses_history(&conversation, at(2)));
        assert!(uses_history(&conversation, at(4)));
        let other = AssistantLiveCursor {
            stream: AssistantLiveStreamId::from_opaque_digest(ContentDigest::of(b"restarted")),
            ..start
        };
        assert!(uses_history(&conversation, other));
        turn.finish(committed());
        for number in 0..MAX_ENDED {
            assert!(!uses_history(&conversation, start));
            begin(&conversation, &format!("later-{number}"))?.finish(committed());
        }
        assert!(uses_history(&conversation, start));
        Ok(())
    }

    #[test]
    fn a_slow_reader_gets_a_gap_and_bounded_batches() -> TestResult {
        let conversation = conversation()?;
        let start = conversation.origin();
        let turn = begin(&conversation, "request-1")?;
        let part = "ä".repeat(1500);
        write(&turn, true, &[part.as_str(); 40]);
        let kept = {
            let mut state = conversation.lock();
            let running = state.running(turn.number).ok_or("running turn")?;
            assert!(running.text.len() <= MAX_ASSISTANT_LIVE_BUFFER_BYTES);
            running.text.clone()
        };
        let (frames, mut after) = read(&conversation, start)?;
        assert!(matches!(
            frames.as_slice(),
            [
                AssistantLiveFrame::Started { .. },
                AssistantLiveFrame::Gap { .. },
                AssistantLiveFrame::Delta { .. },
                ..
            ]
        ));
        let mut seen = text(&frames);
        loop {
            let (frames, next) = read(&conversation, after)?;
            if frames.is_empty() {
                break;
            }
            seen.push_str(&text(&frames));
            after = next;
        }
        assert!(seen == kept);
        Ok(())
    }

    #[tokio::test]
    async fn text_without_current_authority_is_withheld_but_the_end_arrives() -> TestResult {
        let conversation = conversation()?;
        let start = conversation.origin();
        let turn = begin(&conversation, "request-1")?;
        write(&turn, false, &["secret"]);
        let result = conversation.next(start, Duration::ZERO, &mine).await;
        let (frames, after) = checked_frames(start, result)?;
        assert!(matches!(
            frames.as_slice(),
            [AssistantLiveFrame::Started { .. }]
        ));
        write(&turn, true, &["more"]);
        let result = conversation.next(after, Duration::ZERO, &mine).await;
        assert!(checked_frames(after, result)?.0.is_empty());
        turn.finish(TurnEnd::Stopped { user_message: None });
        let result = conversation.next(after, Duration::ZERO, &mine).await;
        assert!(matches!(
            checked_frames(after, result)?.0.as_slice(),
            [AssistantLiveFrame::Ended {
                reason: AssistantLiveEnd::Stopped,
                ..
            }]
        ));
        Ok(())
    }

    #[tokio::test]
    async fn a_waiting_reader_wakes_for_new_text() -> TestResult {
        let conversation = conversation()?;
        let turn = begin(&conversation, "request-1")?;
        let (_, after) = read(&conversation, conversation.origin())?;
        let (result, ()) = tokio::join!(
            conversation.next(after, Duration::from_secs(20), &mine),
            async { write(&turn, true, &["Hello"]) }
        );
        assert_eq!(text(&checked_frames(after, result)?.0), "Hello");
        Ok(())
    }

    #[test]
    fn a_dropped_turn_ends_uncertain_and_ignores_late_text() -> TestResult {
        let conversation = conversation()?;
        let start = conversation.origin();
        let turn = begin(&conversation, "request-1")?;
        let sink = turn.opener()(Arc::new(|| true));
        drop(turn);
        let end = conversation.origin();
        sink.emit(ModelStreamEvent::TextDelta("late".to_owned()));
        assert!(conversation.origin() == end);
        assert!(matches!(
            read(&conversation, start)?.0.as_slice(),
            [
                AssistantLiveFrame::Started { .. },
                AssistantLiveFrame::Ended {
                    reason: AssistantLiveEnd::RefreshRequired,
                    ..
                }
            ]
        ));
        Ok(())
    }

    #[tokio::test]
    async fn queued_messages_start_in_order_and_never_twice() -> TestResult {
        let conversation = conversation()?;
        let cancel = CancelToken::new();
        let running = begin(&conversation, "request-0")?;
        let first = enqueue(&conversation, "request-1")?;
        let second = enqueue(&conversation, "request-2")?;
        for known in ["request-0", "request-1"] {
            assert!(matches!(
                conversation.enqueue(owner(known)),
                Enqueued::Duplicate
            ));
        }
        assert!(first.start(&cancel).is_none());
        running.finish(committed());
        // A message for the current head never overtakes a waiting one.
        assert!(conversation.begin(owner("request-3"), &cancel).is_none());
        assert!(second.start(&cancel).is_none());
        let started = first
            .wait_while(&cancel, || async { Ok(()) })
            .await
            .map_err(|_| "queue")?
            .ok_or("first message did not start")?;
        assert!(second.start(&cancel).is_none());
        started.finish(committed());
        assert!(matches!(
            conversation.enqueue(owner("request-1")),
            Enqueued::Duplicate
        ));
        assert!(second.start(&cancel).is_some());
        Ok(())
    }

    #[tokio::test]
    async fn a_waiting_message_can_leave_the_bounded_queue() -> TestResult {
        let conversation = conversation()?;
        let running = begin(&conversation, "request-0")?;
        let mut tickets = Vec::new();
        for number in 1..=MAX_ASSISTANT_LIVE_QUEUE {
            tickets.push(enqueue(&conversation, &format!("request-{number}"))?);
        }
        assert!(matches!(
            conversation.enqueue(owner("request-9")),
            Enqueued::Full
        ));
        let withdrawn = mine("request-1").ok_or("message ID")?;
        assert!(conversation.withdraw(&withdrawn) == AssistantWithdrawOutcome::Withdrawn);
        assert!(conversation.withdraw(&withdrawn) == AssistantWithdrawOutcome::Unknown);
        let ticket = tickets.remove(0);
        let left = ticket
            .wait_while(&CancelToken::new(), || async { Ok(()) })
            .await;
        assert!(matches!(left, Ok(None)));

        let cancel = CancelToken::new();
        let ticket = tickets.remove(0);
        let (left, ()) = tokio::join!(ticket.wait_while(&cancel, || async { Ok(()) }), async {
            cancel.cancel(CancelReason::User)
        });
        assert!(matches!(left, Ok(None)));
        assert_eq!(conversation.lock().waiting.len(), 6);
        drop(tickets);
        assert!(conversation.lock().waiting.is_empty());
        let revoked = enqueue(&conversation, "request-10")?;
        drop(running);
        let refused = revoked
            .wait_while(&CancelToken::new(), || async { Err(HostError::Revoked) })
            .await;
        assert!(matches!(refused, Err(HostError::Revoked)));
        assert!(conversation.lock().waiting.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_stop_cancels_the_submitted_token_and_reports_the_end() -> TestResult {
        let conversation = conversation()?;
        let cancel = CancelToken::new();
        let turn = conversation
            .begin(owner("request-1"), &cancel)
            .ok_or("a turn is running")?;
        let _waiting = enqueue(&conversation, "request-2")?;
        let id = |request_id| mine(request_id).ok_or("message ID");
        assert!(matches!(
            conversation.request_stop(&id("request-2")?),
            Found::Waiting
        ));
        assert!(!cancel.is_cancelled());
        let Found::Running(number, _) = conversation.request_stop(&id("request-1")?) else {
            return Err("turn not found".into());
        };
        assert_eq!(cancel.reason(), Some(CancelReason::User));
        let (outcome, ()) = tokio::join!(conversation.stop_outcome(number), async {
            turn.finish(committed());
        });
        assert!(matches!(
            outcome,
            AssistantStopOutcome::AlreadyCommitted { .. }
        ));
        assert!(matches!(
            conversation.request_stop(&id("request-1")?),
            Found::Ended(AssistantStopOutcome::AlreadyCommitted { .. })
        ));
        let stopped = TurnEnd::Stopped { user_message: None };
        assert!(stopped.stop_outcome() == AssistantStopOutcome::StoppedBeforeCommit);
        assert!(TurnEnd::RefreshRequired.stop_outcome() == AssistantStopOutcome::Unknown);
        Ok(())
    }

    #[test]
    fn each_thread_has_its_own_view_and_queue() -> TestResult {
        let canonical = conversation()?;
        let [first, second] = ["first", "second"].map(SessionId::from_str);
        let one = canonical.thread(&first)?;
        let two = canonical.thread(&second)?;
        assert!(Arc::ptr_eq(&one, &canonical.thread(&first)?));
        assert!(!Arc::ptr_eq(&one.live, &two.live));

        // A running thread neither blocks the others nor shows them anything.
        let turn = begin(&one.live, "one")?;
        let waiting = enqueue(&one.live, "two")?;
        let main = begin(&canonical, "main")?;
        let other = begin(&two.live, "other")?;
        write(&turn, true, &["private"]);
        for elsewhere in [&canonical, &two.live] {
            assert!(!elsewhere.lock().known(&owner("one").message));
            assert!(!elsewhere.lock().known(&owner("two").message));
            // A position of one thread means nothing in another one.
            assert!(uses_history(elsewhere, one.live.origin()));
        }
        main.finish(committed());
        other.finish(committed());
        assert!(waiting.start(&CancelToken::new()).is_none());
        turn.finish(committed());
        assert!(waiting.start(&CancelToken::new()).is_some());
        Ok(())
    }

    #[tokio::test]
    async fn only_a_listed_thread_is_found_and_an_archived_one_is_marked() -> TestResult {
        use crate::{
            personal_uia_policy::tests::{EPOCH, instance},
            personal_uia_provision::{STORE, open_private},
        };

        let (_root, remote, record) = instance().map_err(|_| "instance")?;
        let directory = open_private(&remote.join(STORE))?;
        let ids = personal_uia_threads::store_test_threads(
            &directory,
            &record.instance,
            &[("Open", false), ("Closed", true)],
        )?;
        let mounted = AssistantInstanceRef {
            key: record.instance.clone(),
            coordinator: harw_protocol::uia::CoordinatorRef {
                epoch: EPOCH,
                node: record.coordinator_node.clone(),
                key_fingerprint: record.coordinator_key,
            },
        };
        let slot = super::super::Slot {
            publication: std::sync::RwLock::default(),
            instance_state: Arc::new(directory),
            live: conversation()?,
            files: None,
        };
        let provider = Provider {
            routes: Arc::new(FleetSubmissions {
                slots: HashMap::from([(mounted.clone(), Arc::new(slot))]),
                home: remote.clone(),
                remote_dir: remote.clone(),
            }),
        };
        let archived = async |id: &ThreadId| provider.archived(&mounted, id).await;
        assert!(matches!(archived(&ids[0]).await, Ok(Some(false))));
        assert!(matches!(archived(&ids[1]).await, Ok(Some(true))));
        let unknown = ThreadId::from_str("thread-unknown");
        assert!(matches!(archived(&unknown).await, Ok(None)));
        // A damaged list is not an empty one.
        std::fs::write(remote.join(STORE).join("threads-v1.sealed"), b"damaged")?;
        assert!(archived(&ids[0]).await.is_err());
        Ok(())
    }

    #[test]
    fn another_device_learns_no_request_and_controls_nothing() -> TestResult {
        let conversation = conversation()?;
        let start = conversation.origin();
        let cancel = CancelToken::new();
        let _turn = conversation
            .begin(owner("request-1"), &cancel)
            .ok_or("a turn is running")?;
        let _waiting = enqueue(&conversation, "request-2")?;
        assert!(matches!(
            read_as(&conversation, start, &stranger)?.0.as_slice(),
            [AssistantLiveFrame::Started {
                request_id: None,
                ..
            }]
        ));
        for request_id in ["request-1", "request-2"] {
            let foreign = stranger(request_id).ok_or("message ID")?;
            assert!(matches!(
                conversation.request_stop(&foreign),
                Found::Unknown
            ));
            assert!(conversation.withdraw(&foreign) == AssistantWithdrawOutcome::Unknown);
        }
        assert!(!cancel.is_cancelled());
        assert!(matches!(
            conversation.queue(&stranger),
            AssistantLiveResult::Queue { running: true, waiting } if waiting.is_empty()
        ));
        assert!(matches!(
            conversation.queue(&mine),
            AssistantLiveResult::Queue { running: true, waiting }
                if matches!(waiting.as_slice(), [row]
                    if row.request_id == "request-2" && row.position == NonZeroU16::MIN)
        ));
        Ok(())
    }

    #[test]
    fn a_refused_reply_ends_clearly_in_both_versions() -> TestResult {
        let conversation = conversation()?;
        let start = conversation.origin();
        let limit = AssistantProviderError::new("harw".to_owned(), None, Some(60), Some("limit"))
            .map_err(|_| "limit text")?;
        let end = TurnEnd::Failed {
            user_message: None,
            error: limit.clone(),
        };
        begin(&conversation, "request-1")?.finish(end.clone());
        assert!(matches!(
            read(&conversation, start)?.0.as_slice(),
            [
                AssistantLiveFrame::Started { .. },
                AssistantLiveFrame::Ended {
                    reason: AssistantLiveEnd::Failed { error },
                    ..
                }
            ] if *error == limit
        ));
        // The refused turn holds nothing back.
        begin(&conversation, "request-2")?.finish(committed());

        // The first version has no failure, but its turn ends for certain.
        for cancelled in [false, true] {
            assert!(matches!(
                end.clone().first_version(cancelled),
                Ok(AssistantSubmitOutcome::RefreshRequired)
            ));
        }
        assert!(TurnEnd::RefreshRequired.first_version(true).is_err());
        Ok(())
    }

    #[test]
    fn a_recorded_tool_keeps_its_source_and_outcome_on_the_wire() -> TestResult {
        use super::used::{Used, UsedOutcome as Outcome, UsedTool as Tool};
        for tool in [
            Tool::Peer,
            Tool::Investigation,
            Tool::Status,
            Tool::Sessions,
            Tool::Web,
            Tool::Work,
            Tool::Proposals,
        ] {
            for outcome in [Outcome::Done, Outcome::Refused, Outcome::Unknown] {
                let stored = Used { tool, outcome };
                assert_eq!(
                    serde_json::to_value(wire_tool(stored))?,
                    serde_json::to_value(stored)?
                );
            }
        }
        for tool in [Tool::HostFiles, Tool::HostCommands] {
            let outcome = Outcome::Done;
            assert!(wire_tool(Used { tool, outcome }).is_none());
        }
        Ok(())
    }

    #[test]
    fn only_supported_purposes_are_applied() {
        use AssistantTurnPurpose as Wire;
        let choose = |text: &str, requested: &[Wire]| selected_purpose(text, requested, None);
        assert_eq!(choose("hi", &[]), Some(PersonalTurnPurpose::Converse));
        assert_eq!(
            choose("hi", &[Wire::Research, Wire::Draft, Wire::Plan]),
            Some(PersonalTurnPurpose::Draft)
        );
        assert_eq!(
            choose("hi", &[Wire::Execute]),
            Some(PersonalTurnPurpose::Converse)
        );
        assert_eq!(
            choose("/persona --purpose=plan the garden", &[Wire::Draft]),
            Some(PersonalTurnPurpose::Plan)
        );
        assert_eq!(choose("/persona --purpose=execute it", &[Wire::Plan]), None);
        assert_eq!(
            choose("/setup why?", &[Wire::Plan]),
            Some(PersonalTurnPurpose::Setup)
        );
        // Without a question, or only named by the peer, nothing is asked.
        assert_eq!(choose("/setup", &[]), Some(PersonalTurnPurpose::Converse));
        assert_eq!(
            choose("hi", &[Wire::Setup]),
            Some(PersonalTurnPurpose::Converse)
        );
        for directed in ["/persona hi", "/recall tea hi", "/recall+persona tea hi"] {
            assert_eq!(
                choose(directed, &[Wire::Plan]),
                Some(PersonalTurnPurpose::Converse)
            );
        }
        assert_eq!(
            choose("please /recall tea", &[Wire::Plan]),
            Some(PersonalTurnPurpose::Plan)
        );
        // The stored default never overrides what the message itself says.
        let cases: [(&str, &[Wire], Wire, PersonalTurnPurpose); 6] = [
            ("hi", &[], Wire::Plan, PersonalTurnPurpose::Plan),
            ("hi", &[Wire::Draft], Wire::Plan, PersonalTurnPurpose::Draft),
            (
                "hi",
                &[Wire::Execute],
                Wire::Plan,
                PersonalTurnPurpose::Converse,
            ),
            ("hi", &[], Wire::Research, PersonalTurnPurpose::Converse),
            (
                "/recall tea hi",
                &[],
                Wire::Plan,
                PersonalTurnPurpose::Converse,
            ),
            (
                "/persona --purpose=draft x",
                &[],
                Wire::Plan,
                PersonalTurnPurpose::Draft,
            ),
        ];
        for (text, requested, stored, expected) in cases {
            assert_eq!(
                selected_purpose(text, requested, Some(stored)),
                Some(expected),
                "{text}"
            );
        }
        for purpose in [Wire::Converse, Wire::Explain, Wire::ExploreIdea] {
            assert_eq!(supported_purpose(purpose).map(Wire::from), Some(purpose));
        }
    }

    #[test]
    fn a_requested_purpose_guides_and_a_restriction_only_narrows() {
        use AssistantTurnPurpose as Wire;
        use AssistantTurnRestriction as Limit;
        let stored = |purpose, restriction| TurnDefaults {
            purpose,
            restriction,
        };
        let none = stored(None, None);
        let turn = |text: &str, asked: &[Wire], defaults, limit| {
            let context = turn_context(text, PersonalTurnPurpose::Converse, asked, defaults, limit);
            (context.purposes().to_vec(), context.restriction())
        };
        assert_eq!(
            turn("hi", &[Wire::Execute], none, None),
            (vec![Wire::Converse, Wire::Execute], None)
        );
        assert_eq!(
            turn("hi", &[Wire::Execute], none, Some(Limit::DiscussOnly)),
            (vec![Wire::Converse], Some(Limit::DiscussOnly))
        );
        assert_eq!(
            turn(
                "hi",
                &[],
                stored(None, Some(Limit::DiscussOnly)),
                Some(Limit::ReadOnly)
            )
            .1,
            Some(Limit::DiscussOnly)
        );
        let research = stored(Some(Wire::Research), None);
        let both = vec![Wire::Converse, Wire::Research];
        assert_eq!(turn("hi", &[], research, None), (both.clone(), None));
        for text in ["/recall tea hi", "/recall-spaces+persona one:x hi"] {
            assert_eq!(
                turn(text, &[Wire::Research], none, Some(Limit::ReadOnly)),
                (vec![Wire::Converse], Some(Limit::ReadOnly)),
                "{text}"
            );
        }
        assert_eq!(
            turn(
                "/recall-spaces one:x hi",
                &[Wire::Research],
                none,
                Some(Limit::ReadOnly)
            ),
            (both, Some(Limit::ReadOnly))
        );
        assert_eq!(
            turn("/recall-spaces one:x hi", &[], research, None),
            (vec![Wire::Converse], None)
        );
        // The words of the owner narrow like the control beside the input.
        let discuss = (vec![Wire::Converse], Some(Limit::DiscussOnly));
        for text in [
            "Delete it. Only discuss, do not act.",
            "Nur besprechen, nicht handeln",
            "I meant discuss it, not do it",
        ] {
            for limit in [None, Some(Limit::ReadOnly)] {
                for defaults in [none, stored(Some(Wire::Execute), Some(Limit::NoTools))] {
                    assert_eq!(
                        turn(text, &[Wire::Execute], defaults, limit),
                        discuss,
                        "{text}"
                    );
                }
            }
        }
        let quoted = "He wrote \"only discuss, do not act\"";
        assert_eq!(
            turn(quoted, &[Wire::Execute], none, None),
            (vec![Wire::Converse, Wire::Execute], None)
        );
    }

    #[test]
    fn a_directive_for_general_memories_is_known_by_its_first_word() {
        for text in [
            "/recall",
            "/recall tea which one?",
            "/recall+persona\ntea",
            "/recall-spaces one:x which?",
            "/recall-spaces+persona one:x which?",
        ] {
            assert!(names_recall(text) && names_purpose(text), "{text}");
        }
        assert!(names_purpose("/persona which tea?") && !names_recall("/persona which tea?"));
        for text in ["", "recall tea", "/recalling tea", "please /recall tea"] {
            assert!(!names_recall(text) && !names_purpose(text), "{text}");
        }
    }
}
