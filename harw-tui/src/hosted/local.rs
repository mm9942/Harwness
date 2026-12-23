//! Terminal for conversations that stay on this device. It has no session
//! port, no hosted driver, no slash-command parser, no clipboard and no
//! export. Nothing typed or shown here reaches a hosted conversation.
//!
//! The data comes from a [`LocalService`]. All its calls run one after the
//! other on one plain thread, never on the thread that draws.

use std::{
    io::{self, IsTerminal},
    num::NonZeroU64,
    sync::Arc,
    time::Duration,
};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use harw_config::UiLanguage;
use jiff::Timestamp;
use ratatui::{Frame, layout::Rect};
use zeroize::Zeroizing;

use super::personal::{PaneEvent, usable};
use crate::i18n::{tr, tr_for, with_language};

mod composer;
mod render;
mod screen;
mod text;
mod worker;

#[cfg(test)]
mod tests;

use screen::Screen;

/// Private text or a private name. Dropping it overwrites it.
pub type Private = Zeroizing<String>;

/// What a conversation may use and what stays behind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalMode {
    /// Stored on this device. A chosen API model may process a question.
    Local,
    /// Stored on this device and processed only inside this program.
    Private,
    /// Never stored. It ends with the opened service.
    Temporary,
}

/// Where a question is processed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Place {
    /// Inside this program, without any connection.
    InProcess,
    /// At a service with this address. A service on this same device is one
    /// too, because it is another program.
    Api { endpoint: String },
}

/// One usable model. Equal values name exactly the same route.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Processor {
    pub provider: String,
    pub model: String,
    pub place: Place,
}

/// How this device knows the assistant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Definition {
    /// Installed here and checked for this summary.
    Installed,
    /// Hosted elsewhere. The time is that of the last successful check.
    LastVerified(Timestamp),
}

/// How long stored questions and answers stay.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Transcript {
    Keep,
    Days(u16),
    Off,
}

/// What applies to the next question. No `Debug`: private names.
pub struct Summary {
    /// Name of the device or server that hosts the assistant.
    pub host: String,
    pub assistant: String,
    pub definition: Definition,
    /// Spaces that questions may read from.
    pub reads: Vec<Private>,
    /// Space that receives new memories.
    pub writes: Option<Private>,
    pub transcript: Transcript,
}

/// One stored conversation. No `Debug`: private name.
pub struct ThreadRow {
    pub name: Private,
    pub turns: u32,
    pub last: Option<Timestamp>,
}

/// One stored question without its text.
pub struct TurnRow {
    pub id: String,
    pub requested: Timestamp,
    /// `false` if no confirmed answer exists. The question may still have
    /// been sent.
    pub answered: bool,
    pub processor: Processor,
    /// The earlier question that this one continued.
    pub previous: Option<String>,
}

/// Text of one stored question. No `Debug`: private text.
pub struct Turn {
    pub id: String,
    pub question: Private,
    pub answer: Private,
    pub records: Vec<RecordUse>,
    /// Names of the remote sources of an older command-line question. This
    /// view cannot choose any.
    pub remote: Vec<String>,
}

/// One space for memories on this device. No `Debug`: private name.
pub struct SpaceRow {
    pub name: Private,
    pub online: bool,
    pub read_only: bool,
    /// Whether questions may read from it.
    pub reads: bool,
    /// Whether it receives new memories.
    pub writes: bool,
    /// `None` if the number is unknown. That is not zero.
    pub records: Option<u32>,
}

/// Whether this device may read a record now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    Until(Timestamp),
    Closed,
}

/// One memory without its text. No `Debug`: private name.
pub struct RecordRow {
    pub fact: Private,
    pub revision: NonZeroU64,
    pub updated: Timestamp,
    pub access: Access,
}

/// One memory with its text. No `Debug`: private text.
pub struct Record {
    pub space: Private,
    pub fact: Private,
    pub revision: NonZeroU64,
    pub updated: Timestamp,
    pub text: Private,
}

/// One exact version of a memory that a question uses.
#[derive(Clone, Eq, PartialEq)]
pub struct RecordUse {
    pub space: Private,
    pub fact: Private,
    pub revision: NonZeroU64,
}

/// One change of the local memory. No `Debug`: private text.
pub enum Change {
    CreateSpace {
        space: Private,
    },
    /// `expected` is the version that was shown. `None` stands for a new
    /// name. The implementation finds the version of a forgotten one itself
    /// and refuses a name that is in use.
    Save {
        space: Private,
        fact: Private,
        expected: Option<NonZeroU64>,
        text: Private,
    },
    /// Let this device read one record for a limited time.
    Release {
        space: Private,
        fact: Private,
    },
    Forget {
        space: Private,
        fact: Private,
        expected: NonZeroU64,
    },
}

/// Something that the confirmation also changes, next to the change itself.
pub enum Effect {
    /// Questions may read from this space.
    Reads { space: Private },
    /// New memories go to this space, instead of the replaced one.
    WritesTo {
        space: Private,
        replaces: Option<Private>,
    },
    /// This device may save in the space until then.
    MaySave { space: Private, until: Timestamp },
    /// This device may read the record until then.
    MayRead {
        space: Private,
        fact: Private,
        until: Timestamp,
    },
    /// The permission to read the changed record ends.
    ReadEnds,
    /// Number of other records that depend on it and go away.
    RemovesRecords(u32),
    /// Number of stored questions that used it and go away.
    RemovesTurns(u32),
}

/// The review of one change. One use, therefore not `Clone`.
pub struct ChangeReview {
    pub id: String,
    pub confirmation: String,
    /// Complete. The owner approves exactly what is listed here.
    pub effects: Vec<Effect>,
    pub expires_at: Timestamp,
}

/// Outcome of a confirmed change.
pub enum Applied {
    Done,
    /// Certainly nothing was changed.
    Refused(LocalError),
    /// May have been changed. Never repeat.
    Unknown,
}

/// A question that still needs a review. No `Debug`: private text.
pub struct Question {
    /// `None` only in a temporary conversation.
    pub thread: Option<Private>,
    pub text: Private,
    pub records: Vec<RecordUse>,
    /// The one stored question that goes along.
    pub previous: Option<String>,
    pub processor: Processor,
}

/// Everything that one confirmation approves. One use, therefore not `Clone`:
/// [`LocalService::confirm`] takes it by value.
pub struct Review {
    /// ID of the question. A stored row later has the same one.
    pub turn: String,
    pub mode: LocalMode,
    pub thread: Option<Private>,
    /// Exactly the text of the question, without any change.
    pub question: Private,
    /// The chosen versions in the chosen order.
    pub records: Vec<RecordUse>,
    pub previous: Option<String>,
    /// Earlier exchanges of a temporary conversation that go along.
    pub carried: u32,
    pub processor: Processor,
    pub expires_at: Timestamp,
    pub transcript: Transcript,
    /// Whether question and answer stay on this device.
    pub stores_turn: bool,
    pub confirmation: String,
}

/// One complete answer. No `Debug`: private text.
pub struct Answer {
    /// ID of the review.
    pub turn: String,
    pub text: Private,
    pub stored: bool,
    /// Oldest exchanges of a temporary conversation that were dropped.
    pub forgotten: u32,
}

/// Outcome of a confirmed question.
pub enum Confirmed {
    Answered(Answer),
    /// Certainly not sent.
    Refused(LocalError),
    /// Already used earlier. Nothing was sent now.
    Used {
        answered: bool,
        stored: bool,
    },
    /// May have been sent. Never repeat.
    Unknown,
}

/// Why something is not possible. It carries no text of the store, no path
/// and no identifier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalError {
    /// Neither an installed assistant nor a verified selection exists here.
    NoAssistant,
    /// Several assistants or devices are possible. The view cannot ask.
    NeedsChoice,
    NoModel,
    Unsupported,
    Unavailable,
    /// The state is not the reviewed or shown one any more.
    Changed,
    Refused,
    /// The earlier question cannot be continued.
    Continuation,
    /// A record cannot be read, for example because its release ended.
    Unreadable,
    TooLong,
    Full,
    Expired,
    /// The temporary conversation is over and forgotten.
    Ended,
}

/// Opens the local store of this device for one mode.
pub trait LocalConnector: Send + Sync {
    /// Called on the thread that also makes all later calls. The service
    /// lives as long as the opened mode.
    ///
    /// # Errors
    /// Returns [`LocalError::NoAssistant`] if this device knows no assistant.
    fn open(&self, mode: LocalMode) -> Result<Box<dyn LocalService>, LocalError>;
}

/// The local store and its models for exactly one mode.
///
/// Every method may block and runs on one own thread without a runtime. An
/// implementation may therefore start runtimes of its own. Errors are typed,
/// so that no text, path or identifier of the store reaches the screen.
///
/// In [`LocalMode::Temporary`] only `summary`, `models`, `prepare` and
/// `confirm` are called. In [`LocalMode::Private`] nothing may use a
/// connection.
pub trait LocalService: Send {
    /// What applies now, for one conversation if it is given.
    ///
    /// # Errors
    /// Returns why the summary cannot be read.
    fn summary(&mut self, thread: Option<&str>) -> Result<Summary, LocalError>;

    /// The models of this mode. In [`LocalMode::Private`] only those with
    /// [`Place::InProcess`].
    ///
    /// # Errors
    /// Returns [`LocalError::NoModel`] if there is none.
    fn models(&mut self) -> Result<Vec<Processor>, LocalError>;

    /// Stored conversations in display order.
    ///
    /// # Errors
    /// Returns why the list cannot be read.
    fn threads(&mut self) -> Result<Vec<ThreadRow>, LocalError>;

    /// Stored questions of one conversation, oldest first. An unknown name is
    /// a new conversation and has none.
    ///
    /// # Errors
    /// Returns why the list cannot be read.
    fn history(&mut self, thread: &str) -> Result<Vec<TurnRow>, LocalError>;

    /// Text of one stored question.
    ///
    /// # Errors
    /// Returns [`LocalError::Unreadable`] once a used record is not released.
    fn turn(&mut self, id: &str) -> Result<Turn, LocalError>;

    /// All spaces of this device in this mode.
    ///
    /// # Errors
    /// Returns why the list cannot be read.
    fn spaces(&mut self) -> Result<Vec<SpaceRow>, LocalError>;

    /// Records of one space, without forgotten ones.
    ///
    /// # Errors
    /// Returns why the list cannot be read.
    fn records(&mut self, space: &str) -> Result<Vec<RecordRow>, LocalError>;

    /// Text of one released record.
    ///
    /// # Errors
    /// Returns [`LocalError::Unreadable`] if it is not released.
    fn record(&mut self, space: &str, fact: &str) -> Result<Record, LocalError>;

    /// Reviews a change and writes nothing. With [`Self::apply_change`] this
    /// is both the saving and the forgetting of a record.
    ///
    /// # Errors
    /// Returns why the change is not possible.
    fn review_change(&mut self, change: &Change) -> Result<ChangeReview, LocalError>;

    /// Applies exactly the reviewed change, or refuses it. Never repeats it.
    fn apply_change(&mut self, change: Change, review: ChangeReview) -> Applied;

    /// Reviews a question. It writes nothing and sends nothing. The review
    /// repeats every value of the question unchanged. A processor at an API
    /// is approved only by [`Place::Api`] in the question.
    ///
    /// A temporary conversation belongs to one processor. Another one starts
    /// without earlier exchanges, so `carried` is zero then.
    ///
    /// # Errors
    /// Returns why the question is not possible.
    fn prepare(&mut self, question: Question) -> Result<Review, LocalError>;

    /// Asks once. Only a request that certainly never left may be
    /// [`Confirmed::Refused`]. Every failure after the approval is used is
    /// [`Confirmed::Unknown`], also in a temporary conversation. An approval
    /// that was used before is [`Confirmed::Used`].
    fn confirm(&mut self, review: Review) -> Confirmed;
}

/// Name of this view.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_local.title", "Local conversations")
}

/// Key and name for the views that lead here.
#[must_use]
pub fn entry(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_local.entry", "Alt+L Local conversations")
}

/// Runs the view on the whole terminal until the owner leaves it. `None`
/// starts with the choice of the mode.
///
/// Must not be called on a thread that drives a runtime.
///
/// # Errors
/// Returns display text if there is no usable terminal.
pub fn run(
    language: UiLanguage,
    connector: Arc<dyn LocalConnector>,
    mode: Option<LocalMode>,
) -> Result<(), String> {
    with_language(language, || run_terminal(connector, mode))
}

fn run_terminal(connector: Arc<dyn LocalConnector>, mode: Option<LocalMode>) -> Result<(), String> {
    let terminal_error = tr(
        "uia_local.terminal",
        "Local conversations need an interactive terminal.",
    );
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(terminal_error.into());
    }
    let mut guard = crate::setup::TerminalGuard::enter().map_err(|_| terminal_error)?;
    let terminal = guard.terminal();
    let mut pane = LocalPane::open(connector, mode);
    let mut dirty = true;
    loop {
        dirty |= pane.tick();
        if dirty {
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    pane.render(frame, area);
                })
                .map_err(|_| terminal_error)?;
            dirty = false;
        }
        if !event::poll(Duration::from_millis(100)).map_err(|_| terminal_error)? {
            continue;
        }
        let step = match event::read().map_err(|_| terminal_error)? {
            Event::Key(key)
                if key.kind != KeyEventKind::Release
                    && key.modifiers == KeyModifiers::CONTROL
                    && matches!(key.code, KeyCode::Char('c' | 'q')) =>
            {
                return Ok(());
            }
            Event::Key(key) => {
                // The window may have changed since the last frame.
                let size = terminal.size().map_err(|_| terminal_error)?;
                pane.usable = usable(size.width, size.height);
                pane.handle_event(PaneEvent::Key(key))
            }
            Event::Paste(value) => pane.handle_event(PaneEvent::Paste(value)),
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => pane.handle_event(PaneEvent::Wheel { up: true }),
                MouseEventKind::ScrollDown => pane.handle_event(PaneEvent::Wheel { up: false }),
                _ => Step::Idle,
            },
            Event::Resize(_, _) => Step::Redraw,
            _ => Step::Idle,
        };
        match step {
            Step::Idle => {}
            Step::Redraw => dirty = true,
            Step::Leave => return Ok(()),
        }
    }
}

/// What the surrounding event loop has to do after an input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Step {
    Idle,
    Redraw,
    /// The owner left the view. All its text is already dropped.
    Leave,
}

/// The complete local view without a terminal of its own.
pub(crate) struct LocalPane {
    screen: Screen,
    usable: bool,
}

impl LocalPane {
    /// `None` starts with the choice of the mode. Esc on the first page then
    /// leaves from there.
    pub(crate) fn open(connector: Arc<dyn LocalConnector>, mode: Option<LocalMode>) -> Self {
        Self {
            screen: Screen::new(connector, mode),
            usable: false,
        }
    }

    /// Takes over replies and deadlines. Returns whether the pane has to be
    /// drawn again.
    pub(crate) fn tick(&mut self) -> bool {
        self.screen.tick()
    }

    pub(crate) fn handle_event(&mut self, event: PaneEvent) -> Step {
        match event {
            PaneEvent::Paste(value) => {
                let value = Zeroizing::new(value);
                if self.usable {
                    self.screen.paste(&value)
                } else {
                    Step::Idle
                }
            }
            _ if !self.usable => Step::Idle,
            PaneEvent::Key(key) => self.screen.key(key),
            PaneEvent::Wheel { up } => self.screen.wheel(up),
        }
    }

    pub(crate) fn render(&mut self, frame: &mut Frame<'_>, area: Rect) {
        self.usable = usable(area.width, area.height);
        render::draw(frame, area, &mut self.screen);
    }
}
