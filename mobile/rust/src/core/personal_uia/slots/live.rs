//! Provisional text of the running reply. It is display only: it settles no
//! receipt, notice or unread item, and the committed history replaces it. A
//! message is still sent over the conversation carrier. The view never holds a
//! connection another read waits for. No item, request or stream position
//! reaches the app, and types with text have no `Debug`.

use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaCarrier, PersonalUiaReader},
    harw_protocol::{
        PortError,
        uia::{
            AssistantCapability, AssistantLiveEnd, AssistantLiveEvent, AssistantLiveFrame,
            AssistantStopOutcome,
        },
    },
    harw_session_remote::{
        AssistantLiveConnection, AssistantLiveCursor, AssistantLiveProgress, ConnectCancellation,
        ConnectFailure, ConnectFailureKind,
    },
    harw_types::{ItemId, ThreadId},
    std::{
        num::NonZeroU64,
        sync::{LazyLock, Mutex, MutexGuard, PoisonError},
        time::Duration,
    },
    tokio::{sync::watch, time::Instant},
    tokio_util::task::AbortOnDropHandle,
};

#[cfg(feature = "onion")]
const DIAL_BUDGET: Duration = Duration::from_secs(45);

/// Changes whenever another assistant read has to wait for a connection.
#[cfg(feature = "onion")]
static ROOM: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::Sender::new(()));

/// Another assistant read waits for a connection. The live view gives way.
#[cfg(feature = "onion")]
pub(in crate::core::personal_uia) fn make_room() {
    ROOM.send_replace(());
}

/// The conversation right admits this view. An older host is noticed only when
/// the view is opened.
pub(super) fn available(visit: &MobilePersonalUiaVisit) -> bool {
    #[cfg(feature = "onion")]
    {
        visit
            .verified_presentation
            .capabilities
            .contains(&AssistantCapability::ReadConversation)
    }
    #[cfg(not(feature = "onion"))]
    {
        let _ = visit;
        false
    }
}

/// What the app does after one step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaLiveStatus {
    /// Adopt the events and call again.
    Following,
    /// The position is gone. Drop the text and call again.
    UseHistory,
    /// Another read needs the connection. Keep the text and call again later.
    Waiting,
    /// The connection was lost. Keep the text and call again later.
    Lost,
    /// This server has no live view. Sending works as before.
    Unsupported,
    /// The access or the visit ended. Drop the text.
    Ended,
}

/// One change of the shown text. A turn number is valid only until
/// `UseHistory` or `Ended`.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaLiveEvent {
    /// Drops the text of an earlier turn. `own` means a message of this device.
    Started {
        turn: u64,
        own: bool,
    },
    /// The next piece, without anything already delivered.
    Text {
        text: String,
    },
    /// Text is missing here.
    Gap,
    /// The history now has the complete reply.
    Committed,
    Stopped,
    /// `None` means the provider gave no such detail.
    Failed {
        provider: String,
        status: Option<u16>,
        message: Option<String>,
    },
    /// It is unknown how the turn ended. Only the history can tell.
    Unclear,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaLiveUpdate {
    pub status: MobilePersonalUiaLiveStatus,
    /// In order. Empty for every status except `Following`.
    pub events: Vec<MobilePersonalUiaLiveEvent>,
    pub can_stop: bool,
    /// A newer committed message is known. Compare it with the shown page.
    pub check_history: bool,
}

impl MobilePersonalUiaLiveUpdate {
    fn empty(status: MobilePersonalUiaLiveStatus) -> Self {
        Self {
            status,
            events: Vec::new(),
            can_stop: false,
            check_history: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaLiveStop {
    Stopped,
    AlreadyFinished,
    NotRunning,
    /// The request may have taken effect. Never repeat it.
    Unknown,
    /// This request stopped nothing.
    Refused,
}

/// The live view of one visit. Call `next` again and again, one at a time.
/// `stop` may run beside it.
#[derive(uniffi::Object)]
pub struct MobilePersonalUiaLive {
    #[cfg(feature = "onion")]
    reader: Arc<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    config_revision: NonZeroU64,
    /// Held by the running step.
    #[cfg(feature = "onion")]
    poll: tokio::sync::Mutex<watch::Receiver<()>>,
    #[cfg(feature = "onion")]
    state: Mutex<State>,
    /// None is the main conversation.
    #[cfg(feature = "onion")]
    thread: Option<ThreadId>,
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// The view of the selected conversation, still without a connection.
    pub fn live_reply(&self) -> Option<Arc<MobilePersonalUiaLive>> {
        #[cfg(feature = "onion")]
        if self.reader.current() && available(self) {
            return Some(Arc::new(MobilePersonalUiaLive {
                reader: Arc::clone(&self.reader),
                config_revision: self.config_revision,
                poll: tokio::sync::Mutex::new(ROOM.subscribe()),
                state: Mutex::default(),
                thread: None,
            }));
        }
        None
    }

    /// The view of a named conversation. An invalid ID gives none, never the
    /// main conversation.
    pub fn thread_live_reply(&self, thread: String) -> Option<Arc<MobilePersonalUiaLive>> {
        #[cfg(feature = "onion")]
        {
            let thread = super::threads::thread_id(&thread)?;
            if self.reader.current() && available(self) {
                return Some(Arc::new(MobilePersonalUiaLive {
                    reader: Arc::clone(&self.reader),
                    config_revision: self.config_revision,
                    poll: tokio::sync::Mutex::new(ROOM.subscribe()),
                    state: Mutex::default(),
                    thread: Some(thread),
                }));
            }
        }
        #[cfg(not(feature = "onion"))]
        let _ = thread;
        None
    }

    /// Whether the newest committed message the view knows is missing on the
    /// shown page. `false` if the view knows none.
    pub fn live_reply_missing(&self, live: Arc<MobilePersonalUiaLive>) -> bool {
        #[cfg(feature = "onion")]
        {
            if !Arc::ptr_eq(&self.reader, &live.reader) {
                return false;
            }
            let Some(newest) = live.state().newest.clone() else {
                return false;
            };
            !self.visible_notes.lock().is_ok_and(|notes| {
                notes.as_ref().is_some_and(|notes| {
                    // A page of another conversation is never incomplete.
                    notes.thread != live.thread
                        || notes.page.messages.iter().any(|row| row.id == newest)
                })
            })
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = live;
            false
        }
    }
}

#[uniffi::export]
impl MobilePersonalUiaLive {
    /// Open the view, or wait for the next frames of an open one. A step ends
    /// early with `Waiting` when another read needs the connection.
    pub async fn next(&self) -> MobilePersonalUiaLiveUpdate {
        #[cfg(feature = "onion")]
        {
            self.advance().await
        }
        #[cfg(not(feature = "onion"))]
        MobilePersonalUiaLiveUpdate::empty(MobilePersonalUiaLiveStatus::Unsupported)
    }

    /// Stop the running reply to a message of this device, never a job. The
    /// request leaves at most once per turn.
    pub async fn stop(&self, turn: u64) -> MobilePersonalUiaLiveStop {
        #[cfg(feature = "onion")]
        {
            self.stop_turn(turn).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = turn;
            MobilePersonalUiaLiveStop::Refused
        }
    }
}

#[cfg(feature = "onion")]
type Carrier = PersonalUiaCarrier<AssistantLiveConnection>;

#[cfg(feature = "onion")]
#[derive(Default)]
struct State {
    view: Option<Arc<Carrier>>,
    cursor: Option<AssistantLiveCursor>,
    reading: Reading,
    /// Newest committed message the view was told about.
    newest: Option<ItemId>,
}

/// Continuity of one turn across polls and reconnects.
#[cfg(feature = "onion")]
#[derive(Default)]
struct Reading {
    turn: Option<NonZeroU64>,
    /// Byte offset after the delivered text.
    end: u32,
    /// Request of an own turn until its stop was sent.
    own: Option<String>,
}

#[cfg(feature = "onion")]
enum Step {
    Opened(Arc<Carrier>),
    Progress(Box<AssistantLiveProgress>),
}

#[cfg(feature = "onion")]
impl Reading {
    fn start(
        &mut self,
        turn: NonZeroU64,
        own: Option<String>,
        out: &mut Vec<MobilePersonalUiaLiveEvent>,
    ) {
        out.push(MobilePersonalUiaLiveEvent::Started {
            turn: turn.get(),
            own: own.is_some(),
        });
        *self = Self {
            turn: Some(turn),
            end: 0,
            own,
        };
    }

    /// Text of a turn whose start was not seen belongs to nobody known.
    fn follow(&mut self, turn: NonZeroU64, out: &mut Vec<MobilePersonalUiaLiveEvent>) {
        if self.turn != Some(turn) {
            self.start(turn, None, out);
        }
    }

    fn adopt(&mut self, frame: AssistantLiveFrame, out: &mut Vec<MobilePersonalUiaLiveEvent>) {
        match frame {
            AssistantLiveFrame::Snapshot { .. } => {}
            AssistantLiveFrame::Started { turn, request_id } => self.start(turn, request_id, out),
            AssistantLiveFrame::Delta { turn, offset, text } => {
                self.follow(turn, out);
                if offset > self.end {
                    out.push(MobilePersonalUiaLiveEvent::Gap);
                }
                let known = usize::try_from(self.end.saturating_sub(offset)).unwrap_or(usize::MAX);
                if let Some(new) = text.get(known..).filter(|new| !new.is_empty()) {
                    out.push(MobilePersonalUiaLiveEvent::Text {
                        text: new.to_owned(),
                    });
                }
                let length = u32::try_from(text.len()).unwrap_or(u32::MAX);
                self.end = self.end.max(offset.saturating_add(length));
            }
            AssistantLiveFrame::Gap {
                turn,
                resume_offset,
            } => {
                self.follow(turn, out);
                if resume_offset > self.end {
                    out.push(MobilePersonalUiaLiveEvent::Gap);
                    self.end = resume_offset;
                }
            }
            AssistantLiveFrame::Committed { .. } => {
                out.push(MobilePersonalUiaLiveEvent::Committed);
                *self = Self::default();
            }
            AssistantLiveFrame::Ended { reason, .. } => {
                out.push(match reason {
                    AssistantLiveEnd::Stopped => MobilePersonalUiaLiveEvent::Stopped,
                    AssistantLiveEnd::Failed { error } => MobilePersonalUiaLiveEvent::Failed {
                        provider: error.provider,
                        status: error.status,
                        message: error.message,
                    },
                    AssistantLiveEnd::RefreshRequired => MobilePersonalUiaLiveEvent::Unclear,
                });
                *self = Self::default();
            }
        }
    }

    /// The own request of this turn. Taken, so that it is sent only once.
    fn take_own(&mut self, turn: u64) -> Option<String> {
        if self.turn.map(NonZeroU64::get) != Some(turn) {
            return None;
        }
        self.own.take()
    }
}

#[cfg(feature = "onion")]
impl State {
    fn can_stop(&self) -> bool {
        self.view.as_ref().is_some_and(|view| view.can_control())
    }

    fn take_stop(&mut self, turn: u64) -> Option<(Arc<Carrier>, String)> {
        let view = self.view.clone().filter(|view| view.can_control())?;
        Some((view, self.reading.take_own(turn)?))
    }

    /// The changes, and whether a newer committed message was named.
    fn adopt(
        &mut self,
        events: Vec<AssistantLiveEvent>,
    ) -> (Vec<MobilePersonalUiaLiveEvent>, bool) {
        let mut out = Vec::with_capacity(events.len());
        let mut check = false;
        for AssistantLiveEvent { frame, .. } in events {
            match &frame {
                AssistantLiveFrame::Snapshot { head } => {
                    self.newest.clone_from(head);
                    check = head.is_some();
                }
                AssistantLiveFrame::Committed {
                    assistant_message, ..
                } => {
                    self.newest = Some(assistant_message.clone());
                    check = true;
                }
                _ => {}
            }
            self.reading.adopt(frame, &mut out);
        }
        (out, check)
    }

    fn finish(
        &mut self,
        result: Result<Step, MobilePersonalUiaLiveStatus>,
    ) -> MobilePersonalUiaLiveUpdate {
        match result {
            Ok(Step::Opened(view)) => {
                self.view = Some(view);
                MobilePersonalUiaLiveUpdate {
                    can_stop: self.can_stop(),
                    ..MobilePersonalUiaLiveUpdate::empty(MobilePersonalUiaLiveStatus::Following)
                }
            }
            Ok(Step::Progress(progress)) => match *progress {
                AssistantLiveProgress::Frames { events, cursor } => {
                    self.cursor = Some(cursor);
                    let (events, check_history) = self.adopt(events);
                    MobilePersonalUiaLiveUpdate {
                        status: MobilePersonalUiaLiveStatus::Following,
                        events,
                        can_stop: self.can_stop(),
                        check_history,
                    }
                }
                AssistantLiveProgress::UseHistory => {
                    // A restarted host counts its turns from the beginning.
                    *self = Self {
                        view: self.view.take(),
                        ..Self::default()
                    };
                    MobilePersonalUiaLiveUpdate::empty(MobilePersonalUiaLiveStatus::UseHistory)
                }
            },
            Err(status) => {
                self.view = None;
                if matches!(
                    status,
                    MobilePersonalUiaLiveStatus::Ended | MobilePersonalUiaLiveStatus::Unsupported
                ) {
                    *self = Self::default();
                }
                MobilePersonalUiaLiveUpdate::empty(status)
            }
        }
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaLive {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn advance(&self) -> MobilePersonalUiaLiveUpdate {
        let Ok(mut room) = self.poll.try_lock() else {
            return MobilePersonalUiaLiveUpdate::empty(MobilePersonalUiaLiveStatus::Waiting);
        };
        if !self.reader.current() {
            return self.state().finish(Err(MobilePersonalUiaLiveStatus::Ended));
        }
        let (view, cursor) = {
            let state = self.state();
            (state.view.clone(), state.cursor.clone())
        };
        if view.is_none() {
            // Before the slot is tried: an old request must not end the new
            // view, and a later one must not be missed.
            drop(room.borrow_and_update());
        }
        let task = AbortOnDropHandle::new(self.reader.runtime.spawn(step(
            Arc::clone(&self.reader),
            self.config_revision,
            self.thread.clone(),
            view,
            cursor,
        )));
        let result = tokio::select! {
            biased;
            _ = room.changed() => Err(MobilePersonalUiaLiveStatus::Waiting),
            result = task => result.unwrap_or(Err(MobilePersonalUiaLiveStatus::Lost)),
        };
        self.state().finish(result)
    }

    async fn stop_turn(&self, turn: u64) -> MobilePersonalUiaLiveStop {
        if !self.reader.current() {
            return MobilePersonalUiaLiveStop::Refused;
        }
        let Some((view, request_id)) = self.state().take_stop(turn) else {
            return MobilePersonalUiaLiveStop::Refused;
        };
        let reader = Arc::clone(&self.reader);
        let config_revision = self.config_revision;
        let thread = self.thread.clone();
        let task = self.reader.runtime.spawn(async move {
            let cancellation = reader.stop.child_token();
            let _cancel_on_drop = cancellation.clone().drop_guard();
            view.stop(
                &reader.expected,
                config_revision,
                thread.as_ref(),
                &request_id,
                &cancellation,
            )
            .await
        });
        AbortOnDropHandle::new(task)
            .await
            .map_or(MobilePersonalUiaLiveStop::Unknown, stop_outcome)
    }
}

#[cfg(feature = "onion")]
async fn step(
    reader: Arc<PersonalUiaReader>,
    config_revision: NonZeroU64,
    thread: Option<ThreadId>,
    view: Option<Arc<Carrier>>,
    cursor: Option<AssistantLiveCursor>,
) -> Result<Step, MobilePersonalUiaLiveStatus> {
    let cancellation = reader.stop.child_token();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let work = async {
        let Some(view) = &view else {
            return open(&reader, &cancellation).await.map(Step::Opened);
        };
        view.next(
            &reader.expected,
            config_revision,
            thread.as_ref(),
            cursor.as_ref(),
            &cancellation,
        )
        .await
        .map(|progress| Step::Progress(Box::new(progress)))
        .map_err(|error| poll_failure(&error))
    };
    let result = tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(MobilePersonalUiaLiveStatus::Ended),
        () = reader.route.lifetime.retired() => Err(MobilePersonalUiaLiveStatus::Ended),
        result = work => result,
    };
    if reader.current() {
        result
    } else {
        Err(MobilePersonalUiaLiveStatus::Ended)
    }
}

/// Dial only with a free slot. This never waits for one, so it cannot stand in
/// the way of another read.
#[cfg(feature = "onion")]
async fn open(
    reader: &PersonalUiaReader,
    cancellation: &ConnectCancellation,
) -> Result<Arc<Carrier>, MobilePersonalUiaLiveStatus> {
    let slot = reader
        .shared
        .personal_uia_carriers
        .get()
        .and_then(|slots| Arc::clone(slots).try_acquire_owned().ok())
        .ok_or(MobilePersonalUiaLiveStatus::Waiting)?;
    let deadline = Instant::now() + DIAL_BUDGET;
    // Only the managed dial keeps the deadline by itself.
    let connection = tokio::time::timeout_at(
        deadline,
        Box::pin(reader.shared.dialer.connect_assistant_live(
            &reader.route,
            &reader.profile,
            &reader.local,
            reader.link.backend.managed_rollover(),
            deadline,
            cancellation,
        )),
    )
    .await
    .map_err(|_| MobilePersonalUiaLiveStatus::Lost)?
    .map_err(|failure| dial_failure(&failure))?;
    let epoch = reader.expected.coordinator.epoch.get();
    if !reader.current()
        || reader.link.backend.host_epoch() != epoch
        || connection.coordinator_epoch() != epoch
    {
        return Err(MobilePersonalUiaLiveStatus::Ended);
    }
    Ok(Arc::new(PersonalUiaCarrier {
        connection,
        _slot: slot,
    }))
}

#[cfg(feature = "onion")]
fn dial_failure(failure: &ConnectFailure) -> MobilePersonalUiaLiveStatus {
    if AssistantLiveConnection::is_unavailable(failure) {
        return MobilePersonalUiaLiveStatus::Unsupported;
    }
    match failure.kind() {
        ConnectFailureKind::AuthorityDenied
        | ConnectFailureKind::AuthorityRevoked
        | ConnectFailureKind::PinMismatch
        | ConnectFailureKind::Configuration
        | ConnectFailureKind::InsufficientTransport
        | ConnectFailureKind::Cancelled => MobilePersonalUiaLiveStatus::Ended,
        _ => MobilePersonalUiaLiveStatus::Lost,
    }
}

#[cfg(feature = "onion")]
fn poll_failure(error: &PortError) -> MobilePersonalUiaLiveStatus {
    match error {
        PortError::Revoked | PortError::Denied(_) | PortError::NotFound => {
            MobilePersonalUiaLiveStatus::Ended
        }
        PortError::Busy(_) => MobilePersonalUiaLiveStatus::Waiting,
        _ => MobilePersonalUiaLiveStatus::Lost,
    }
}

/// Only an answer of the host tells what happened to the reply.
#[cfg(feature = "onion")]
fn stop_outcome(result: Result<AssistantStopOutcome, PortError>) -> MobilePersonalUiaLiveStop {
    match result {
        Ok(AssistantStopOutcome::StoppedBeforeCommit) => MobilePersonalUiaLiveStop::Stopped,
        Ok(AssistantStopOutcome::AlreadyCommitted { .. }) => {
            MobilePersonalUiaLiveStop::AlreadyFinished
        }
        Ok(AssistantStopOutcome::NotRunning) => MobilePersonalUiaLiveStop::NotRunning,
        Err(PortError::Denied(_) | PortError::Revoked | PortError::NotFound) => {
            MobilePersonalUiaLiveStop::Refused
        }
        Ok(AssistantStopOutcome::Unknown) | Err(_) => MobilePersonalUiaLiveStop::Unknown,
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::{MobilePersonalUiaLiveEvent as Event, MobilePersonalUiaLiveStatus as Status, *};
    use harw_protocol::uia::AssistantProviderError;
    use harw_session_remote::ConnectStage;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const TURN: NonZeroU64 = NonZeroU64::MIN;

    fn started(request_id: Option<&str>) -> AssistantLiveFrame {
        AssistantLiveFrame::Started {
            turn: TURN,
            request_id: request_id.map(str::to_owned),
        }
    }

    fn delta(offset: u32, text: &str) -> AssistantLiveFrame {
        AssistantLiveFrame::Delta {
            turn: TURN,
            offset,
            text: text.into(),
        }
    }

    fn committed() -> AssistantLiveFrame {
        AssistantLiveFrame::Committed {
            turn: TURN,
            user_message: ItemId::from_str("question"),
            assistant_message: ItemId::from_str("answer"),
        }
    }

    fn text(text: &str) -> Event {
        Event::Text { text: text.into() }
    }

    fn batch(
        reading: &mut Reading,
        frames: impl IntoIterator<Item = AssistantLiveFrame>,
    ) -> Vec<Event> {
        let mut out = Vec::new();
        for frame in frames {
            reading.adopt(frame, &mut out);
        }
        out
    }

    #[test]
    fn text_continues_over_two_batches() {
        let mut reading = Reading::default();
        let first = batch(&mut reading, [started(Some("request")), delta(0, "Hel")]);
        assert!(first == [Event::Started { turn: 1, own: true }, text("Hel")]);
        assert!(batch(&mut reading, [delta(3, "lo")]) == [text("lo")]);
    }

    #[test]
    fn repeated_text_appears_once_at_byte_offsets() {
        let mut reading = Reading::default();
        batch(&mut reading, [started(None), delta(0, "Grüße")]);
        // Two of the five characters need two bytes.
        assert!(batch(&mut reading, [delta(0, "Grüße"), delta(2, "üß")]).is_empty());
        assert!(batch(&mut reading, [delta(4, "ße, 👩")]) == [text(", 👩")]);
        assert!(batch(&mut reading, [delta(13, "!")]) == [text("!")]);
    }

    #[test]
    fn a_skipped_offset_is_one_gap() {
        let gap = AssistantLiveFrame::Gap {
            turn: TURN,
            resume_offset: 10,
        };
        let mut reading = Reading::default();
        batch(&mut reading, [started(None), delta(0, "ab")]);
        let named = batch(&mut reading, [gap.clone(), delta(10, "cd")]);
        assert!(named == [Event::Gap, text("cd")]);
        assert!(batch(&mut reading, [delta(20, "ef")]) == [Event::Gap, text("ef")]);
        // A repeated gap is already covered by the shown text.
        assert!(batch(&mut reading, [gap]).is_empty());
    }

    #[test]
    fn text_without_a_seen_start_is_never_an_own_turn() {
        let mut reading = Reading::default();
        let events = batch(&mut reading, [delta(4, "text")]);
        let foreign = Event::Started {
            turn: 1,
            own: false,
        };
        assert!(events == [foreign, Event::Gap, text("text")]);
        assert!(reading.take_own(1).is_none());
    }

    #[test]
    fn a_stop_request_is_taken_once_and_only_for_its_turn() {
        let mut reading = Reading::default();
        batch(&mut reading, [started(Some("request"))]);
        assert!(reading.take_own(2).is_none());
        assert_eq!(reading.take_own(1).as_deref(), Some("request"));
        assert!(reading.take_own(1).is_none());
        batch(&mut reading, [started(Some("request")), committed()]);
        assert!(reading.take_own(1).is_none());
    }

    #[test]
    fn each_end_resets_the_turn_and_unknown_details_stay_unknown() -> TestResult {
        let error = AssistantProviderError::new("provider".into(), None, None, None)
            .map_err(|_| "provider error")?;
        let ended = |reason| AssistantLiveFrame::Ended { turn: TURN, reason };
        let failed = Event::Failed {
            provider: "provider".into(),
            status: None,
            message: None,
        };
        for (end, event) in [
            (committed(), Event::Committed),
            (ended(AssistantLiveEnd::Stopped), Event::Stopped),
            (ended(AssistantLiveEnd::Failed { error }), failed),
            (ended(AssistantLiveEnd::RefreshRequired), Event::Unclear),
        ] {
            let mut reading = Reading::default();
            batch(&mut reading, [started(Some("request")), delta(0, "text")]);
            assert!(batch(&mut reading, [end]) == [event]);
            assert!(reading.turn.is_none() && reading.end == 0 && reading.own.is_none());
        }
        Ok(())
    }

    #[test]
    fn a_pause_keeps_the_turn_and_an_end_drops_it() {
        for (status, kept) in [
            (Status::Waiting, true),
            (Status::Lost, true),
            (Status::Ended, false),
            (Status::Unsupported, false),
        ] {
            let mut state = State::default();
            let (_, check) = state.adopt(vec![AssistantLiveEvent {
                sequence: TURN,
                frame: AssistantLiveFrame::Snapshot {
                    head: Some(ItemId::from_str("newest")),
                },
            }]);
            assert!(check);
            batch(&mut state.reading, [started(Some("request"))]);
            let update = state.finish(Err(status));
            assert_eq!(update.status, status);
            assert!(update.events.is_empty() && !update.can_stop && !update.check_history);
            assert_eq!(state.reading.turn.is_some(), kept);
            assert_eq!(state.newest.is_some(), kept);
        }
    }

    #[test]
    fn a_restarted_stream_forgets_turn_and_newest_message() {
        let mut state = State {
            newest: Some(ItemId::from_str("newest")),
            ..State::default()
        };
        batch(&mut state.reading, [started(None), delta(0, "text")]);
        let update = state.finish(Ok(Step::Progress(Box::new(
            AssistantLiveProgress::UseHistory,
        ))));
        assert_eq!(update.status, Status::UseHistory);
        assert!(state.reading.turn.is_none() && state.reading.end == 0);
        assert!(state.newest.is_none() && state.cursor.is_none());
    }

    #[test]
    fn only_a_refused_hello_means_unsupported() {
        let status = |stage, kind| dial_failure(&ConnectFailure::new(stage, kind));
        for kind in [
            ConnectFailureKind::AuthorityDenied,
            ConnectFailureKind::UnsupportedRoute,
        ] {
            assert_eq!(
                status(ConnectStage::SessionHello, kind),
                Status::Unsupported
            );
            assert_ne!(status(ConnectStage::Dial, kind), Status::Unsupported);
        }
        for (kind, expected) in [
            (ConnectFailureKind::AuthorityRevoked, Status::Ended),
            (ConnectFailureKind::PinMismatch, Status::Ended),
            (ConnectFailureKind::Cancelled, Status::Ended),
            (ConnectFailureKind::Timeout, Status::Lost),
            (ConnectFailureKind::Unavailable, Status::Lost),
        ] {
            assert_eq!(status(ConnectStage::SessionHello, kind), expected);
        }
    }

    #[test]
    fn an_uncertain_stop_is_never_reported_as_an_answer() {
        for (result, expected) in [
            (
                Ok(AssistantStopOutcome::StoppedBeforeCommit),
                MobilePersonalUiaLiveStop::Stopped,
            ),
            (
                Ok(AssistantStopOutcome::Unknown),
                MobilePersonalUiaLiveStop::Unknown,
            ),
            (
                Err(PortError::Transport("lost".into())),
                MobilePersonalUiaLiveStop::Unknown,
            ),
            (
                Err(PortError::Denied("watching only".into())),
                MobilePersonalUiaLiveStop::Refused,
            ),
        ] {
            assert_eq!(stop_outcome(result), expected);
        }
    }

    #[test]
    fn a_later_request_for_room_is_seen_after_the_earlier_ones() -> TestResult {
        let mut room = ROOM.subscribe();
        make_room();
        drop(room.borrow_and_update());
        make_room();
        assert!(room.has_changed()?);
        Ok(())
    }
}
