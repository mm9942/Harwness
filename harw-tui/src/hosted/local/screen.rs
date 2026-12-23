//! State and rules of the local view. A question or a change always goes
//! through a review and a separate key. A review is moved into the worker, so
//! no path can use it twice.

use std::{collections::VecDeque, num::NonZeroU64, sync::Arc};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use harw_memory::{FactStore, routing::federation::MAX_SELECTION};
use jiff::Timestamp;

use super::{
    Access, Applied, Change, ChangeReview, Confirmed, LocalConnector, LocalError, LocalMode, Place,
    Private, Processor, Question, Record, RecordRow, RecordUse, Review, SpaceRow, Step, Summary,
    ThreadRow,
    composer::{Composer, Edit},
    worker::{Body, Conversation, Opened, Polled, Reply, Request, Row, Worker},
};

/// Longest question and longest memory in bytes, as the store accepts them.
pub(super) const TEXT_BYTES: usize = 3 * 1024;
/// Longest name in bytes, as the store accepts it.
const NAME_BYTES: usize = 60;
/// Answered questions loaded at once.
const PAGE: usize = 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Page {
    Modes,
    Threads,
    Conversation,
    Spaces,
    Records,
    Record,
    Models,
    Summary,
    Failed(LocalError),
}

/// What the worker does now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Wait {
    Opening,
    Loading,
    Preparing,
    Confirming,
    Reviewing,
    Applying,
}

impl Wait {
    fn of(request: &Request) -> Self {
        match request {
            Request::Prepare(_) => Self::Preparing,
            Request::Confirm(_) => Self::Confirming,
            Request::ReviewChange(_) => Self::Reviewing,
            Request::Apply(..) => Self::Applying,
            Request::Summary { .. }
            | Request::Models
            | Request::Threads
            | Request::Conversation { .. }
            | Request::Spaces
            | Request::Records { .. }
            | Request::Record { .. } => Self::Loading,
        }
    }

    /// Whether Esc can give the step up. A confirmed one cannot be taken back.
    pub(super) fn cancels(self) -> bool {
        !matches!(self, Self::Confirming | Self::Applying)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Notice {
    Error(LocalError),
    ChooseModel,
    Limit(usize),
    Name,
    Taken,
    PicksFull,
    PickAdded,
    PickRemoved,
    NoPrevious,
    Hold,
    Done,
    ChangeUnknown,
}

/// One selectable row of the current page.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Action {
    Mode(LocalMode),
    NewThread,
    Thread(usize),
    NewSpace,
    Space(usize),
    NewRecord,
    Record(usize),
    /// Use the shown record in the next question or stop using it.
    Pick,
    Edit,
    Forget,
    Model(usize),
}

pub(super) enum OwnState {
    Sending,
    Answered {
        text: Private,
        stored: bool,
        forgotten: u32,
    },
    Used {
        answered: bool,
        stored: bool,
    },
    Unknown,
}

/// A question confirmed in this view. Its text never returns to the composer
/// unless it certainly was not sent.
pub(super) struct Own {
    id: String,
    pub(super) question: Private,
    pub(super) records: Vec<RecordUse>,
    pub(super) processor: Processor,
    pub(super) state: OwnState,
}

/// The open conversation. It survives visits to the other pages.
pub(super) struct Chat {
    /// `None` only in a temporary conversation.
    pub(super) thread: Option<Private>,
    /// `None` while nothing is loaded.
    pub(super) rows: Option<Vec<Row>>,
    pub(super) older: usize,
    shown: usize,
    pub(super) own: Vec<Own>,
    pub(super) draft: Composer,
    pub(super) picks: Vec<RecordUse>,
    pub(super) previous: Option<String>,
}

impl Chat {
    fn new(thread: Option<Private>) -> Self {
        Self {
            thread,
            rows: None,
            older: 0,
            shown: PAGE,
            own: Vec::new(),
            draft: Composer::new(TEXT_BYTES, true),
            picks: Vec::new(),
            previous: None,
        }
    }

    /// Text of a loaded question.
    pub(super) fn question(&self, id: &str) -> Option<&str> {
        self.rows.iter().flatten().find_map(|row| match &row.body {
            Body::Text(turn) if turn.id == id => Some(turn.question.as_str()),
            _ => None,
        })
    }
}

/// The space whose records are listed.
pub(super) struct OpenSpace {
    pub(super) name: Private,
    online: bool,
    pub(super) read_only: bool,
    pub(super) rows: Option<Vec<RecordRow>>,
}

pub(super) struct OpenRecord {
    pub(super) space: Private,
    pub(super) fact: Private,
    until: Timestamp,
    pub(super) body: Option<Record>,
}

pub(super) enum EditKind {
    Thread,
    Space,
    Fact {
        space: Private,
    },
    Text {
        space: Private,
        fact: Private,
        expected: Option<NonZeroU64>,
    },
}

pub(super) struct Editor {
    pub(super) kind: EditKind,
    pub(super) composer: Composer,
}

impl Editor {
    fn name(kind: EditKind) -> Self {
        Self {
            kind,
            composer: Composer::new(NAME_BYTES, false),
        }
    }
}

pub(super) enum Overlay {
    Question(Box<Review>),
    Change(Change, ChangeReview),
}

impl Overlay {
    fn expires_at(&self) -> Timestamp {
        match self {
            Self::Question(review) => review.expires_at,
            Self::Change(_, review) => review.expires_at,
        }
    }
}

/// What is discarded after a separate key.
pub(super) enum Discard {
    /// The unsent question, by leaving the mode.
    Mode,
    /// The unsent question, by opening another conversation.
    Thread(Private),
    Editor,
}

/// The change that is being applied, without its text.
struct Changing {
    space: Private,
    fact: Option<Private>,
    /// Whether answers from the record are out of date afterwards.
    rewrites: bool,
}

#[derive(Default)]
pub(super) struct Scroll {
    pub(super) at: usize,
    pub(super) maximum: usize,
    pub(super) step: usize,
}

impl Scroll {
    fn up(&mut self, lines: usize) {
        self.at = self.at.saturating_sub(lines);
    }

    fn down(&mut self, lines: usize) {
        self.at = self.at.saturating_add(lines).min(self.maximum);
    }
}

pub(super) struct Screen {
    connector: Arc<dyn LocalConnector>,
    /// The caller chose the mode, so there is no page before it.
    fixed: bool,
    pub(super) mode: Option<LocalMode>,
    worker: Option<Worker>,
    pub(super) wait: Option<Wait>,
    queue: VecDeque<Request>,
    pub(super) page: Page,
    pub(super) summary: Option<Summary>,
    pub(super) models: Option<Vec<Processor>>,
    pub(super) model: Option<Processor>,
    pub(super) threads: Option<Vec<ThreadRow>>,
    pub(super) chat: Option<Chat>,
    pub(super) spaces: Option<Vec<SpaceRow>>,
    pub(super) space: Option<OpenSpace>,
    pub(super) record: Option<OpenRecord>,
    pub(super) editor: Option<Editor>,
    changing: Option<Changing>,
    pub(super) overlay: Option<Overlay>,
    pub(super) discard: Option<Discard>,
    pub(super) notice: Option<Notice>,
    pub(super) selected: usize,
    pub(super) focus_changed: bool,
    pub(super) scroll: Scroll,
    /// Show the newest question once the page is drawn.
    pub(super) to_end: bool,
    pub(super) overlay_scroll: Scroll,
    /// The end of the open review was drawn.
    pub(super) reviewed_end: bool,
}

fn confirms(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('y' | 'Y')) && (key.modifiers - KeyModifiers::SHIFT).is_empty()
}

fn allowed(mode: Option<LocalMode>, processor: &Processor) -> bool {
    match mode {
        Some(LocalMode::Private) => processor.place == Place::InProcess,
        Some(LocalMode::Local | LocalMode::Temporary) => true,
        None => false,
    }
}

impl Screen {
    pub(super) fn new(connector: Arc<dyn LocalConnector>, mode: Option<LocalMode>) -> Self {
        let mut screen = Self {
            connector,
            fixed: mode.is_some(),
            mode: None,
            worker: None,
            wait: None,
            queue: VecDeque::new(),
            page: Page::Modes,
            summary: None,
            models: None,
            model: None,
            threads: None,
            chat: None,
            spaces: None,
            space: None,
            record: None,
            editor: None,
            changing: None,
            overlay: None,
            discard: None,
            notice: None,
            selected: 0,
            focus_changed: false,
            scroll: Scroll::default(),
            to_end: false,
            overlay_scroll: Scroll::default(),
            reviewed_end: false,
        };
        if let Some(mode) = mode {
            screen.enter(mode);
        }
        screen
    }

    fn temporary(&self) -> bool {
        self.mode == Some(LocalMode::Temporary)
    }

    /// Whether this mode has stored conversations and memories.
    pub(super) fn stored(&self) -> bool {
        matches!(self.mode, Some(LocalMode::Local | LocalMode::Private))
    }

    /// Whether F5 has something to load.
    pub(super) fn reloads(&self) -> bool {
        match self.page {
            Page::Modes => false,
            Page::Conversation => self.stored() || self.worker.is_none(),
            _ => true,
        }
    }

    /// Whether Esc leaves the view instead of going to another page.
    pub(super) fn first_page(&self) -> bool {
        match self.page {
            Page::Modes => true,
            Page::Threads | Page::Failed(_) => self.fixed,
            Page::Conversation => self.fixed && self.temporary(),
            _ => false,
        }
    }

    /// The processor of the open review or of the question on its way,
    /// otherwise the chosen one.
    pub(super) fn destination(&self) -> Option<&Processor> {
        if let Some(Overlay::Question(review)) = &self.overlay {
            return Some(&review.processor);
        }
        self.chat
            .as_ref()
            .and_then(|chat| {
                chat.own
                    .iter()
                    .find(|own| matches!(own.state, OwnState::Sending))
            })
            .map(|own| &own.processor)
            .or(self.model.as_ref())
    }

    /// Whether the composer of the conversation takes keys on this page.
    pub(super) fn composes(&self) -> bool {
        self.page == Page::Conversation && self.chat.is_some() && self.editor.is_none()
    }

    /// Whether the shown record is part of the next question.
    pub(super) fn picked(&self) -> bool {
        self.chat
            .as_ref()
            .zip(self.record.as_ref().and_then(|open| open.body.as_ref()))
            .is_some_and(|(chat, record)| {
                chat.picks.iter().any(|pick| {
                    pick.space == record.space
                        && pick.fact == record.fact
                        && pick.revision == record.revision
                })
            })
    }

    /// Selectable rows of the page, in display order.
    pub(super) fn actions(&self) -> Vec<Action> {
        if self.editor.is_some() {
            return Vec::new();
        }
        match self.page {
            Page::Modes => [LocalMode::Local, LocalMode::Private, LocalMode::Temporary]
                .map(Action::Mode)
                .to_vec(),
            Page::Threads => std::iter::once(Action::NewThread)
                .chain((0..self.threads.as_ref().map_or(0, Vec::len)).map(Action::Thread))
                .collect(),
            Page::Spaces => std::iter::once(Action::NewSpace)
                .chain((0..self.spaces.as_ref().map_or(0, Vec::len)).map(Action::Space))
                .collect(),
            Page::Records => {
                let Some(space) = &self.space else {
                    return Vec::new();
                };
                (space.online && !space.read_only)
                    .then_some(Action::NewRecord)
                    .into_iter()
                    .chain((0..space.rows.as_ref().map_or(0, Vec::len)).map(Action::Record))
                    .collect()
            }
            Page::Record => {
                if self.record.as_ref().is_none_or(|open| open.body.is_none()) {
                    return Vec::new();
                }
                let mut actions = Vec::new();
                if self.chat.is_some() {
                    actions.push(Action::Pick);
                }
                if self.space.as_ref().is_some_and(|space| !space.read_only) {
                    actions.extend([Action::Edit, Action::Forget]);
                }
                actions
            }
            Page::Models => (0..self.models.as_ref().map_or(0, Vec::len))
                .map(Action::Model)
                .collect(),
            Page::Conversation | Page::Summary | Page::Failed(_) => Vec::new(),
        }
    }

    // Worker

    fn enter(&mut self, mode: LocalMode) {
        self.reset();
        self.mode = Some(mode);
        if mode == LocalMode::Temporary {
            self.chat = Some(Chat::new(None));
            self.show(Page::Conversation);
            self.open_worker();
        } else {
            self.show(Page::Threads);
            self.request(Request::Threads);
        }
    }

    /// Drops everything of the opened mode.
    fn reset(&mut self) {
        self.mode = None;
        self.worker = None;
        self.wait = None;
        self.queue.clear();
        self.summary = None;
        self.models = None;
        self.model = None;
        self.threads = None;
        self.chat = None;
        self.spaces = None;
        self.space = None;
        self.record = None;
        self.editor = None;
        self.changing = None;
        self.overlay = None;
        self.discard = None;
        self.notice = None;
    }

    fn open_worker(&mut self) -> bool {
        let Some(mode) = self.mode else {
            return false;
        };
        self.worker = Worker::open(Arc::clone(&self.connector), mode);
        if self.worker.is_none() {
            self.show(Page::Failed(LocalError::Unavailable));
            return false;
        }
        self.wait = Some(Wait::Opening);
        true
    }

    /// Only for requests that load or review. After a lost worker they start
    /// a new one.
    fn request(&mut self, request: Request) {
        if self.worker.is_none() && !self.open_worker() {
            return;
        }
        self.queue.push_back(request);
        self.pump();
    }

    fn pump(&mut self) {
        if self.wait.is_some() {
            return;
        }
        let Some(request) = self.queue.pop_front() else {
            return;
        };
        let wait = Wait::of(&request);
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.send(request))
        {
            self.wait = Some(wait);
        } else {
            self.lost(Some(wait));
        }
    }

    /// Takes over replies and deadlines.
    pub(super) fn tick(&mut self) -> bool {
        let mut dirty = false;
        while let Some(worker) = &self.worker {
            match worker.poll() {
                Polled::Empty => break,
                Polled::Reply(reply) => self.receive(reply),
                Polled::Lost => {
                    let wait = self.wait.take();
                    self.lost(wait);
                }
            }
            dirty = true;
        }
        self.expire(Timestamp::now()) || dirty
    }

    fn expire(&mut self, now: Timestamp) -> bool {
        let mut dirty = false;
        if self
            .overlay
            .as_ref()
            .is_some_and(|overlay| overlay.expires_at() <= now)
        {
            self.overlay = None;
            self.notice = Some(Notice::Error(LocalError::Expired));
            dirty = true;
        }
        if self.page == Page::Record
            && self.record.as_ref().is_some_and(|open| open.until <= now)
            && self.changing.is_none()
            && self.overlay.is_none()
            && self.editor.is_none()
        {
            // The release of the shown text ended. A text that the owner
            // edits is a draft and stays.
            self.show(Page::Records);
            self.notice = Some(Notice::Error(LocalError::Unreadable));
            dirty = true;
        }
        dirty
    }

    /// The worker is gone without a reply. A confirmed step may have
    /// happened, so its outcome is unknown and nothing is loaded or repeated.
    fn lost(&mut self, wait: Option<Wait>) {
        self.worker = None;
        self.wait = None;
        self.queue.clear();
        self.overlay = None;
        match wait {
            Some(Wait::Confirming) => {
                self.settle(Confirmed::Unknown, false);
                self.forget_temporary();
            }
            Some(Wait::Applying) => self.changed(Applied::Unknown, false),
            _ => {
                self.forget_temporary();
                self.show(Page::Failed(LocalError::Unavailable));
            }
        }
    }

    /// Gives up a request that has no effect. The next one opens the store
    /// again.
    fn abandon(&mut self) {
        self.worker = None;
        self.wait = None;
        self.queue.clear();
        self.forget_temporary();
    }

    /// The service held the only copy of a temporary conversation. Exchanges
    /// with an unknown outcome stay visible.
    fn forget_temporary(&mut self) {
        if !self.temporary() {
            return;
        }
        if let Some(chat) = &mut self.chat
            && !chat.own.is_empty()
        {
            chat.own
                .retain(|own| matches!(own.state, OwnState::Unknown));
            self.notice = Some(Notice::Error(LocalError::Ended));
        }
    }

    // Replies

    fn receive(&mut self, reply: Reply) {
        self.wait = None;
        match reply {
            Reply::Opened(Ok(opened)) => self.opened(opened),
            Reply::Opened(Err(error)) => {
                self.worker = None;
                self.queue.clear();
                self.summary = None;
                self.show(Page::Failed(error));
            }
            Reply::Summary(result) => self.summary = self.loaded(result),
            Reply::Models(result) => self.take_models(result),
            Reply::Threads(result) => self.threads = self.loaded(result),
            Reply::Conversation(result) => {
                let loaded = self.loaded(result);
                self.conversation(loaded);
            }
            Reply::Spaces(result) => self.spaces = self.loaded(result),
            Reply::Records(result) => {
                let rows = self.loaded(result);
                if let Some(space) = &mut self.space {
                    space.rows = rows;
                }
            }
            Reply::Record(result) => {
                let record = self.loaded(result);
                if let Some(open) = &mut self.record {
                    open.body = record
                        .filter(|record| record.space == open.space && record.fact == open.fact);
                }
            }
            Reply::Reviewed(change, Ok(review)) => {
                if review.expires_at <= Timestamp::now() {
                    self.notice = Some(Notice::Error(LocalError::Expired));
                } else {
                    self.open_overlay(Overlay::Change(change, review));
                }
            }
            Reply::Reviewed(_, Err(error)) | Reply::Prepared(Err(error)) => self.fail(error),
            Reply::Applied(applied) => self.changed(applied, true),
            Reply::Prepared(Ok(review)) => match self.refusal(&review) {
                Some(error) => self.notice = Some(Notice::Error(error)),
                None => self.open_overlay(Overlay::Question(review)),
            },
            Reply::Confirmed(confirmed) => self.settle(confirmed, true),
        }
        self.pump();
    }

    /// A list that cannot be read is unknown and never shown as empty.
    fn loaded<T>(&mut self, result: Result<T, LocalError>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.fail(error);
                None
            }
        }
    }

    fn fail(&mut self, error: LocalError) {
        if matches!(error, LocalError::NoAssistant | LocalError::NeedsChoice) {
            self.queue.clear();
            self.show(Page::Failed(error));
            return;
        }
        if error == LocalError::Ended && self.temporary() {
            self.forget_temporary();
        }
        self.note(Notice::Error(error));
    }

    /// The outcome of a change stays visible while the lists load again.
    fn note(&mut self, notice: Notice) {
        if !matches!(self.notice, Some(Notice::Done | Notice::ChangeUnknown)) {
            self.notice = Some(notice);
        }
    }

    fn opened(&mut self, opened: Opened) {
        self.summary = Some(opened.summary);
        self.take_models(opened.models);
        if let Some(thread) = self.chat.as_ref().and_then(|chat| chat.thread.clone()) {
            self.queue.push_back(Request::Summary {
                thread: Some(thread),
            });
        }
    }

    /// Only a model of this list can be chosen. In a private conversation a
    /// model outside this program does not exist, whatever the service says.
    fn take_models(&mut self, result: Result<Vec<Processor>, LocalError>) {
        let models = match result {
            Err(LocalError::NoModel) => {
                self.note(Notice::Error(LocalError::NoModel));
                Some(Vec::new())
            }
            result => self.loaded(result),
        }
        .map(|mut models| {
            models.retain(|processor| allowed(self.mode, processor));
            models
        });
        let rows = models.as_deref().unwrap_or_default();
        if self
            .model
            .as_ref()
            .is_some_and(|chosen| !rows.contains(chosen))
        {
            self.model = None;
        }
        if self.model.is_none()
            && let [only] = rows
            && only.place == Place::InProcess
        {
            self.model = Some(only.clone());
        }
        self.models = models;
    }

    fn conversation(&mut self, loaded: Option<Conversation>) {
        let Some(chat) = &mut self.chat else {
            return;
        };
        let Some(loaded) = loaded else {
            chat.rows = None;
            chat.older = 0;
            return;
        };
        chat.own
            .retain(|own| !loaded.rows.iter().any(|row| row.turn.id == own.id));
        chat.rows = Some(loaded.rows);
        chat.older = loaded.older;
        if chat
            .previous
            .as_deref()
            .is_some_and(|id| chat.question(id).is_none())
        {
            chat.previous = None;
            self.note(Notice::Error(LocalError::Changed));
        }
    }

    // Questions

    fn ask(&mut self) {
        let Some(chat) = &self.chat else {
            return;
        };
        if chat.draft.is_blank() {
            return;
        }
        let Some(processor) = self
            .model
            .clone()
            .filter(|processor| allowed(self.mode, processor))
        else {
            self.notice = Some(Notice::ChooseModel);
            return;
        };
        let question = Question {
            thread: chat.thread.clone(),
            text: Private::new(chat.draft.text().to_owned()),
            records: chat.picks.clone(),
            previous: chat.previous.clone(),
            processor,
        };
        self.request(Request::Prepare(question));
    }

    /// Why this is not the review of exactly the written question.
    fn refusal(&self, review: &Review) -> Option<LocalError> {
        let same = self.mode == Some(review.mode)
            && self.model.as_ref() == Some(&review.processor)
            && allowed(self.mode, &review.processor)
            && !(self.temporary() && review.stores_turn)
            && self.chat.as_ref().is_some_and(|chat| {
                review.thread == chat.thread
                    && review.question.as_str() == chat.draft.text()
                    && review.records == chat.picks
                    && review.previous == chat.previous
            });
        if !same {
            Some(LocalError::Changed)
        } else if review.expires_at <= Timestamp::now() {
            Some(LocalError::Expired)
        } else {
            None
        }
    }

    fn open_overlay(&mut self, overlay: Overlay) {
        self.overlay = Some(overlay);
        // The renderer must measure the whole review before a key can
        // confirm it.
        self.overlay_scroll = Scroll {
            at: 0,
            maximum: usize::MAX,
            step: 1,
        };
        self.reviewed_end = false;
    }

    fn send(&mut self, review: Box<Review>) {
        // Only the service that made the review can confirm it.
        let refusal = if self.worker.is_none() {
            Some(LocalError::Unavailable)
        } else {
            self.refusal(&review)
        };
        if let Some(error) = refusal {
            self.notice = Some(Notice::Error(error));
            return;
        }
        let Some(chat) = &mut self.chat else {
            return;
        };
        chat.own.push(Own {
            id: review.turn.clone(),
            question: chat.draft.take(),
            records: review.records.clone(),
            processor: review.processor.clone(),
            state: OwnState::Sending,
        });
        self.to_end = true;
        self.request(Request::Confirm(review));
    }

    /// Takes over the outcome of the question on its way. Only a question
    /// that certainly was not sent returns to the composer.
    fn settle(&mut self, confirmed: Confirmed, reload: bool) {
        let Some(chat) = &mut self.chat else {
            return;
        };
        let Some(at) = chat
            .own
            .iter()
            .position(|own| matches!(own.state, OwnState::Sending))
        else {
            return;
        };
        let state = match confirmed {
            Confirmed::Refused(error) => {
                let own = chat.own.remove(at);
                chat.draft.set(&own.question);
                self.fail(error);
                return;
            }
            Confirmed::Answered(answer) if answer.turn == chat.own[at].id => OwnState::Answered {
                text: answer.text,
                stored: answer.stored,
                forgotten: answer.forgotten,
            },
            Confirmed::Used { answered, stored } => OwnState::Used { answered, stored },
            // An answer to another question is no confirmed answer.
            Confirmed::Answered(_) | Confirmed::Unknown => OwnState::Unknown,
        };
        chat.own[at].state = state;
        chat.picks.clear();
        chat.previous = None;
        self.to_end = true;
        self.threads = None;
        if reload && self.stored() {
            self.load_conversation();
        }
    }

    fn load_conversation(&mut self) {
        let Some((thread, shown)) = self
            .chat
            .as_ref()
            .and_then(|chat| Some((chat.thread.clone()?, chat.shown)))
        else {
            return;
        };
        self.request(Request::Conversation { thread, shown });
    }

    fn load_summary(&mut self) {
        let thread = self.chat.as_ref().and_then(|chat| chat.thread.clone());
        self.request(Request::Summary { thread });
    }

    /// The next older question that can be continued, then none.
    fn cycle_previous(&mut self) {
        let Some(chat) = &mut self.chat else {
            return;
        };
        let ids: Vec<&str> = chat
            .rows
            .iter()
            .flatten()
            .rev()
            .filter_map(|row| match &row.body {
                Body::Text(turn) => Some(turn.id.as_str()),
                Body::Unreadable | Body::Unanswered => None,
            })
            .collect();
        if ids.is_empty() {
            self.notice = Some(Notice::NoPrevious);
        }
        let next = match &chat.previous {
            None => ids.first(),
            Some(current) => ids
                .iter()
                .position(|id| id == current)
                .and_then(|at| ids.get(at + 1)),
        }
        .map(|id| (*id).to_owned());
        chat.previous = next;
        self.to_end = true;
    }

    /// Opens another conversation. The current one is dropped with its text.
    fn start(&mut self, thread: Private) {
        self.chat = Some(Chat::new(Some(thread)));
        self.show(Page::Conversation);
        self.load_conversation();
        self.load_summary();
    }

    fn open_thread(&mut self, thread: Private) {
        let Some(chat) = &self.chat else {
            self.start(thread);
            return;
        };
        if chat.thread.as_ref() == Some(&thread) {
            self.show(Page::Conversation);
            self.load_conversation();
        } else if chat.draft.is_empty() {
            self.start(thread);
        } else {
            self.discard = Some(Discard::Thread(thread));
        }
    }

    // Memory

    fn pick(&mut self) {
        let picked = self.picked();
        let Some((chat, record)) = self
            .chat
            .as_mut()
            .zip(self.record.as_ref().and_then(|open| open.body.as_ref()))
        else {
            return;
        };
        let named = |pick: &RecordUse| pick.space == record.space && pick.fact == record.fact;
        if picked {
            chat.picks.retain(|pick| !named(pick));
            self.notice = Some(Notice::PickRemoved);
            return;
        }
        let wanted = RecordUse {
            space: record.space.clone(),
            fact: record.fact.clone(),
            revision: record.revision,
        };
        // An older version of the same record is replaced by the shown one.
        if let Some(pick) = chat.picks.iter_mut().find(|pick| named(pick)) {
            *pick = wanted;
        } else if chat.picks.len() < MAX_SELECTION {
            chat.picks.push(wanted);
        } else {
            self.notice = Some(Notice::PicksFull);
            return;
        }
        self.notice = Some(Notice::PickAdded);
    }

    fn edit_record(&mut self) {
        let Some(record) = self.record.as_ref().and_then(|open| open.body.as_ref()) else {
            return;
        };
        let mut composer = Composer::new(TEXT_BYTES, true);
        // The store ends every text with a line break of its own.
        let text = record.text.strip_suffix('\n').unwrap_or(&record.text);
        if !composer.set(text) {
            self.notice = Some(Notice::Limit(TEXT_BYTES));
            return;
        }
        self.editor = Some(Editor {
            kind: EditKind::Text {
                space: record.space.clone(),
                fact: record.fact.clone(),
                expected: Some(record.revision),
            },
            composer,
        });
    }

    fn submit_editor(&mut self) {
        let Some(editor) = &self.editor else {
            return;
        };
        let text = Private::new(editor.composer.text().to_owned());
        let change = match &editor.kind {
            EditKind::Text {
                space,
                fact,
                expected,
            } => {
                if editor.composer.is_blank() {
                    return;
                }
                Change::Save {
                    space: space.clone(),
                    fact: fact.clone(),
                    expected: *expected,
                    text,
                }
            }
            _ if !FactStore::is_valid_name(&text) => {
                self.notice = Some(Notice::Name);
                return;
            }
            EditKind::Thread => {
                self.editor = None;
                self.open_thread(text);
                return;
            }
            EditKind::Space => {
                if self.spaces.iter().flatten().any(|space| space.name == text) {
                    self.notice = Some(Notice::Taken);
                    return;
                }
                Change::CreateSpace { space: text }
            }
            EditKind::Fact { space } => {
                if self
                    .space
                    .as_ref()
                    .and_then(|open| open.rows.as_ref())
                    .is_some_and(|rows| rows.iter().any(|row| row.fact == text))
                {
                    self.notice = Some(Notice::Taken);
                    return;
                }
                self.editor = Some(Editor {
                    kind: EditKind::Text {
                        space: space.clone(),
                        fact: text,
                        expected: None,
                    },
                    composer: Composer::new(TEXT_BYTES, true),
                });
                return;
            }
        };
        self.request(Request::ReviewChange(change));
    }

    fn apply(&mut self, change: Change, review: ChangeReview) {
        let refusal = if self.worker.is_none() {
            Some(LocalError::Unavailable)
        } else if review.expires_at <= Timestamp::now() {
            Some(LocalError::Expired)
        } else {
            None
        };
        if let Some(error) = refusal {
            self.notice = Some(Notice::Error(error));
            return;
        }
        let (space, fact, rewrites) = match &change {
            Change::CreateSpace { space } => (space, None, false),
            Change::Save { space, fact, .. } | Change::Forget { space, fact, .. } => {
                (space, Some(fact.clone()), true)
            }
            Change::Release { space, fact } => (space, Some(fact.clone()), false),
        };
        self.changing = Some(Changing {
            space: space.clone(),
            fact,
            rewrites,
        });
        self.request(Request::Apply(change, review));
    }

    fn changed(&mut self, applied: Applied, reload: bool) {
        let Some(changing) = self.changing.take() else {
            return;
        };
        let notice = match applied {
            Applied::Refused(error) => {
                // An open editor keeps its text.
                self.fail(error);
                return;
            }
            Applied::Done => Notice::Done,
            Applied::Unknown => Notice::ChangeUnknown,
        };
        self.editor = None;
        self.spaces = None;
        if let Some((chat, fact)) = self.chat.as_mut().zip(changing.fact.as_ref()) {
            let named = |pick: &RecordUse| pick.space == changing.space && pick.fact == *fact;
            chat.picks.retain(|pick| !named(pick));
            if changing.rewrites {
                // The store removes these answers as well.
                chat.rows = None;
                chat.own.retain(|own| {
                    !matches!(own.state, OwnState::Answered { .. })
                        || !own.records.iter().any(named)
                });
            }
        }
        // A lost store closes the space while the editor keeps its text.
        let listed = changing.fact.is_some() && self.space.is_some();
        if listed {
            self.show(Page::Records);
            if let Some(space) = &mut self.space {
                space.rows = None;
            }
        } else {
            self.show(Page::Spaces);
        }
        self.notice = Some(notice);
        if !reload {
            return;
        }
        if listed {
            self.request(Request::Records {
                space: changing.space,
            });
        } else {
            self.request(Request::Spaces);
        }
        if changing.rewrites {
            self.load_conversation();
        }
        self.load_summary();
    }

    // Pages

    fn show(&mut self, page: Page) {
        self.page = page;
        self.selected = 0;
        self.focus_changed = false;
        self.scroll = Scroll::default();
        self.to_end = page == Page::Conversation;
        if page != Page::Record {
            self.record = None;
        }
        if !matches!(page, Page::Record | Page::Records) {
            self.space = None;
        }
    }

    fn show_threads(&mut self) {
        self.show(Page::Threads);
        self.request(Request::Threads);
    }

    /// The open conversation, otherwise the list of them.
    fn home(&mut self) {
        if self.chat.is_some() {
            self.show(Page::Conversation);
        } else {
            self.show(Page::Threads);
            if self.threads.is_none() {
                self.request(Request::Threads);
            }
        }
    }

    fn back(&mut self) -> Step {
        match self.page {
            Page::Modes => {
                self.reset();
                return Step::Leave;
            }
            Page::Threads | Page::Failed(_) => return self.leave_mode(),
            Page::Conversation if self.temporary() => return self.leave_mode(),
            Page::Conversation => self.show_threads(),
            Page::Record => {
                self.show(Page::Records);
                self.load_records(false);
            }
            Page::Records => {
                self.show(Page::Spaces);
                if self.spaces.is_none() {
                    self.request(Request::Spaces);
                }
            }
            Page::Spaces | Page::Models | Page::Summary => self.home(),
        }
        Step::Redraw
    }

    fn leave_mode(&mut self) -> Step {
        if self
            .chat
            .as_ref()
            .is_some_and(|chat| !chat.draft.is_empty())
        {
            self.discard = Some(Discard::Mode);
            return Step::Redraw;
        }
        self.finish()
    }

    fn finish(&mut self) -> Step {
        self.reset();
        self.show(Page::Modes);
        if self.fixed {
            Step::Leave
        } else {
            Step::Redraw
        }
    }

    fn load_records(&mut self, again: bool) {
        let Some(space) = self
            .space
            .as_ref()
            .filter(|open| again || open.rows.is_none())
            .map(|open| open.name.clone())
        else {
            return;
        };
        self.request(Request::Records { space });
    }

    fn reload(&mut self) {
        match self.page {
            Page::Modes => {}
            Page::Threads => self.request(Request::Threads),
            Page::Conversation if self.temporary() => {
                if self.worker.is_none() {
                    self.open_worker();
                }
            }
            Page::Conversation => {
                self.load_conversation();
                self.load_summary();
            }
            Page::Spaces => self.request(Request::Spaces),
            Page::Records => self.load_records(true),
            Page::Record => {
                if let Some(open) = &self.record {
                    let (space, fact) = (open.space.clone(), open.fact.clone());
                    self.request(Request::Record { space, fact });
                }
            }
            Page::Models => self.request(Request::Models),
            Page::Summary => self.load_summary(),
            Page::Failed(_) => {
                self.abandon();
                self.show(if self.chat.is_some() {
                    Page::Conversation
                } else {
                    Page::Threads
                });
                self.reload();
            }
        }
    }

    fn choose(&mut self) {
        let Some(action) = self.actions().get(self.selected).copied() else {
            return;
        };
        match action {
            Action::Mode(mode) => self.enter(mode),
            Action::NewThread => self.editor = Some(Editor::name(EditKind::Thread)),
            Action::NewSpace => self.editor = Some(Editor::name(EditKind::Space)),
            Action::NewRecord => {
                if let Some(space) = self.space.as_ref().map(|open| open.name.clone()) {
                    self.editor = Some(Editor::name(EditKind::Fact { space }));
                }
            }
            Action::Thread(at) => {
                if let Some(thread) = self.threads.as_ref().and_then(|rows| rows.get(at)) {
                    self.open_thread(thread.name.clone());
                }
            }
            Action::Space(at) => {
                let Some(row) = self.spaces.as_ref().and_then(|rows| rows.get(at)) else {
                    return;
                };
                let open = OpenSpace {
                    name: row.name.clone(),
                    online: row.online,
                    read_only: row.read_only,
                    rows: None,
                };
                self.show(Page::Records);
                self.space = Some(open);
                self.load_records(true);
            }
            Action::Record(at) => self.open_record(at),
            Action::Pick => self.pick(),
            Action::Edit => self.edit_record(),
            Action::Forget => {
                if let Some(record) = self.record.as_ref().and_then(|open| open.body.as_ref()) {
                    let change = Change::Forget {
                        space: record.space.clone(),
                        fact: record.fact.clone(),
                        expected: record.revision,
                    };
                    self.request(Request::ReviewChange(change));
                }
            }
            Action::Model(at) => {
                let chosen = self
                    .models
                    .as_ref()
                    .and_then(|models| models.get(at))
                    .filter(|processor| allowed(self.mode, processor))
                    .cloned();
                if chosen.is_some() {
                    self.model = chosen;
                    self.home();
                }
            }
        }
    }

    fn open_record(&mut self, at: usize) {
        let Some((space, row)) = self
            .space
            .as_ref()
            .and_then(|open| Some((open.name.clone(), open.rows.as_ref()?.get(at)?)))
        else {
            return;
        };
        let (fact, access) = (row.fact.clone(), row.access);
        match access {
            Access::Until(until) if until > Timestamp::now() => {
                self.show(Page::Record);
                self.record = Some(OpenRecord {
                    space: space.clone(),
                    fact: fact.clone(),
                    until,
                    body: None,
                });
                self.request(Request::Record { space, fact });
            }
            Access::Until(_) | Access::Closed => {
                self.request(Request::ReviewChange(Change::Release { space, fact }));
            }
        }
    }

    // Input

    pub(super) fn wheel(&mut self, up: bool) -> Step {
        let scroll = self.active_scroll();
        if up {
            scroll.up(3);
        } else {
            scroll.down(3);
        }
        Step::Redraw
    }

    fn active_scroll(&mut self) -> &mut Scroll {
        if self.overlay.is_some() {
            &mut self.overlay_scroll
        } else {
            self.to_end = false;
            &mut self.scroll
        }
    }

    pub(super) fn paste(&mut self, value: &str) -> Step {
        if self.wait.is_some() || self.overlay.is_some() || self.discard.is_some() {
            return Step::Idle;
        }
        let composes = self.composes();
        let composer = if let Some(editor) = &mut self.editor {
            &mut editor.composer
        } else if composes && let Some(chat) = &mut self.chat {
            &mut chat.draft
        } else {
            return Step::Idle;
        };
        self.notice = (!composer.insert(value)).then_some(Notice::Limit(composer.limit()));
        Step::Redraw
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Step {
        if key.kind == KeyEventKind::Release {
            return Step::Idle;
        }
        let press = key.kind == KeyEventKind::Press;
        let count = if self.wait.is_some() || self.overlay.is_some() {
            0
        } else {
            self.actions().len()
        };
        match key.code {
            KeyCode::PageUp | KeyCode::PageDown => {
                let scroll = self.active_scroll();
                let step = scroll.step.max(1);
                if key.code == KeyCode::PageUp {
                    scroll.up(step);
                } else {
                    scroll.down(step);
                }
                return Step::Redraw;
            }
            KeyCode::Up if count == 0 => {
                self.active_scroll().up(1);
                return Step::Redraw;
            }
            KeyCode::Down if count == 0 => {
                self.active_scroll().down(1);
                return Step::Redraw;
            }
            _ => {}
        }
        if self.discard.is_some() {
            return if press { self.decide(key) } else { Step::Idle };
        }
        if let Some(wait) = self.wait {
            return if press && key.code == KeyCode::Esc {
                self.interrupt(wait)
            } else {
                Step::Idle
            };
        }
        if self.overlay.is_some() {
            return if press {
                self.review_key(key)
            } else {
                Step::Idle
            };
        }
        if press {
            self.notice = None;
        }
        if self.editor.is_some() {
            return self.editor_key(key, press);
        }
        if press && let Some(step) = self.action_key(key) {
            return step;
        }
        let selected = self.selected.min(count.saturating_sub(1));
        match key.code {
            KeyCode::Up => {
                self.selected = (selected + count - 1) % count;
                self.focus_changed = true;
            }
            KeyCode::Down => {
                self.selected = (selected + 1) % count;
                self.focus_changed = true;
            }
            KeyCode::Enter if press && key.modifiers.is_empty() => {
                if self.composes() {
                    self.ask();
                } else {
                    self.selected = selected;
                    self.choose();
                }
            }
            _ if self.composes() => {
                if let Some(chat) = &mut self.chat {
                    match chat.draft.key(key) {
                        Edit::Done => {}
                        Edit::Refused => {
                            self.notice = Some(Notice::Limit(chat.draft.limit()));
                        }
                        Edit::Ignored => return Step::Idle,
                    }
                }
            }
            _ => return Step::Idle,
        }
        Step::Redraw
    }

    fn decide(&mut self, key: KeyEvent) -> Step {
        let Some(discard) = self.discard.take() else {
            return Step::Idle;
        };
        if confirms(key) {
            match discard {
                Discard::Mode => return self.finish(),
                Discard::Thread(thread) => self.start(thread),
                Discard::Editor => self.editor = None,
            }
        }
        Step::Redraw
    }

    fn interrupt(&mut self, wait: Wait) -> Step {
        match wait {
            Wait::Confirming | Wait::Applying => {
                self.notice = Some(Notice::Hold);
                Step::Redraw
            }
            Wait::Preparing | Wait::Reviewing => {
                self.abandon();
                Step::Redraw
            }
            Wait::Opening | Wait::Loading => {
                // Only an open review is given up, the page loads on.
                if self.overlay.take().is_some() {
                    return Step::Redraw;
                }
                // The store may only open again for a review. Its text
                // belongs to this page.
                let stay = self.editor.is_some()
                    || self.queue.iter().any(|request| {
                        matches!(request, Request::Prepare(_) | Request::ReviewChange(_))
                    });
                self.abandon();
                if stay { Step::Redraw } else { self.back() }
            }
        }
    }

    fn review_key(&mut self, key: KeyEvent) -> Step {
        if key.code == KeyCode::Esc {
            self.overlay = None;
            return Step::Redraw;
        }
        if !confirms(key)
            || !self.reviewed_end
            || self.overlay_scroll.at != self.overlay_scroll.maximum
        {
            return Step::Idle;
        }
        self.notice = None;
        match self.overlay.take() {
            Some(Overlay::Question(review)) => self.send(review),
            Some(Overlay::Change(change, review)) => self.apply(change, review),
            None => {}
        }
        Step::Redraw
    }

    fn editor_key(&mut self, key: KeyEvent, press: bool) -> Step {
        let Some(editor) = &mut self.editor else {
            return Step::Idle;
        };
        match key.code {
            KeyCode::Esc if press => {
                if editor.composer.is_empty() {
                    self.editor = None;
                } else {
                    self.discard = Some(Discard::Editor);
                }
            }
            KeyCode::Enter if key.modifiers.is_empty() => {
                if press {
                    self.submit_editor();
                }
            }
            _ => match editor.composer.key(key) {
                Edit::Done => {}
                Edit::Refused => self.notice = Some(Notice::Limit(editor.composer.limit())),
                Edit::Ignored => return Step::Idle,
            },
        }
        Step::Redraw
    }

    /// Keys that work next to the composer and the rows.
    fn action_key(&mut self, key: KeyEvent) -> Option<Step> {
        if key.code == KeyCode::Esc {
            return Some(self.back());
        }
        if key.modifiers == KeyModifiers::ALT && self.composes() && self.stored() {
            match key.code {
                KeyCode::Char('p') => self.cycle_previous(),
                KeyCode::Char(digit @ '1'..='8') => {
                    let at = digit as usize - '1' as usize;
                    let chat = self.chat.as_mut()?;
                    if at < chat.picks.len() {
                        chat.picks.remove(at);
                        self.notice = Some(Notice::PickRemoved);
                    }
                }
                _ => return None,
            }
            return Some(Step::Redraw);
        }
        if !key.modifiers.is_empty() {
            return None;
        }
        let open = !matches!(self.page, Page::Modes | Page::Failed(_));
        match key.code {
            KeyCode::F(5) => self.reload(),
            KeyCode::F(2) if open && self.stored() => self.show_threads(),
            KeyCode::F(3) if open => {
                self.show(Page::Models);
                match &self.models {
                    None => self.request(Request::Models),
                    Some(models) => {
                        self.selected = models
                            .iter()
                            .position(|model| self.model.as_ref() == Some(model))
                            .unwrap_or_default();
                    }
                }
            }
            KeyCode::F(4) if open && self.stored() => {
                self.show(Page::Spaces);
                self.request(Request::Spaces);
            }
            KeyCode::F(6) if self.composes() => {
                let chat = self.chat.as_mut().filter(|chat| chat.older > 0)?;
                chat.shown = chat.shown.saturating_add(PAGE);
                self.load_conversation();
            }
            KeyCode::F(9) if open => {
                self.show(Page::Summary);
                self.load_summary();
            }
            _ => return None,
        }
        Some(Step::Redraw)
    }
}
