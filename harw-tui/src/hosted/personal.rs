//! Terminal for one remote personal Assistant. This renderer has no session
//! port, slash-command parser, shell completion or private-room fallback.

use std::{
    collections::HashMap,
    io::{self, IsTerminal},
    sync::Arc,
    time::{Duration, Instant},
};

use crate::i18n::{current_language, tr, tr_args, tr_args_for, tr_for};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use harw_config::UiLanguage;
use harw_protocol::project_memory::ProjectId;
use harw_protocol::uia::{
    AssistantEffectiveTurn, AssistantMemoryRow, AssistantSetupStepId, AssistantTurnPurpose,
    AssistantTurnRestriction, AssistantUsedTool, AssistantUsedToolKind, AssistantUsedToolOutcome,
    MAX_ASSISTANT_SUBMIT_TEXT_BYTES,
};
use ratatui::layout::Rect;
use tokio::sync::mpsc::{
    Receiver, Sender,
    error::{TryRecvError, TrySendError},
};
use unicode_segmentation::UnicodeSegmentation;
use zeroize::{Zeroize, Zeroizing};

mod documents;
pub use documents::{DocumentKind, DocumentReader};
mod notebook;
mod owner;
pub mod slots;
mod timing;
pub use owner::OwnerEditor;
pub use timing::{ReminderSource, TimingEditor, clock_minutes};
pub(super) mod render;
pub use notebook::{FullNote, LinkPage, LinkSubject, NoteEditor, NotebookCommand, format_note};
use slots::{
    Domain, attachments, chat_settings,
    live::{Action as LiveAction, LivePhase, LiveUpdate},
    projects, threads,
};

/// Pause between two history reads after live replies.
const RELOAD_PAUSE: Duration = Duration::from_secs(2);

/// Directive in front of a message with facts. The driver writes it. Here it
/// only counts in the byte limit.
const RECALL_DIRECTIVE: &str = "/recall-spaces ";
/// Most facts one message can name.
const MAX_FACTS: usize = 8;
/// Starts a question that the host answers from its own setup checks.
const SETUP_DIRECTIVE: &str = "/setup";

/// The draft as a setup question. `None` if it is another command or gets too
/// long. The draft then stays as it is.
fn setup_question(draft: &str, limit: usize) -> Option<Zeroizing<String>> {
    let rest = draft.trim_start();
    let text = Zeroizing::new(if rest == SETUP_DIRECTIVE {
        format!("{SETUP_DIRECTIVE} ")
    } else if rest.split(char::is_whitespace).next() == Some(SETUP_DIRECTIVE) {
        rest.to_owned()
    } else if rest.starts_with('/') {
        return None;
    } else {
        format!("{SETUP_DIRECTIVE} {rest}")
    });
    (text.len() <= limit).then_some(text)
}

/// One remembered fact exactly as it was shown. It grants nothing. The driver
/// reads the fact again and refuses every difference.
#[derive(Clone)]
pub struct FactPick {
    pub row: AssistantMemoryRow,
    /// Digest of server, assistant, configuration and grant of the shown view.
    pub context: String,
    pub sharing: std::num::NonZeroU64,
    pub until: Instant,
}

impl FactPick {
    fn names(&self, row: &AssistantMemoryRow) -> bool {
        self.row.space == row.space && self.row.fact == row.fact
    }
}

/// Every copy wipes its private names, wherever it is given up.
impl Drop for FactPick {
    fn drop(&mut self) {
        self.row.space.zeroize();
        self.row.fact.zeroize();
        self.context.zeroize();
    }
}

/// Purposes the composer offers, in the order of its key.
const PURPOSES: [Option<AssistantTurnPurpose>; 10] = [
    None,
    Some(AssistantTurnPurpose::Converse),
    Some(AssistantTurnPurpose::Explain),
    Some(AssistantTurnPurpose::ExploreIdea),
    Some(AssistantTurnPurpose::Draft),
    Some(AssistantTurnPurpose::Plan),
    Some(AssistantTurnPurpose::Research),
    Some(AssistantTurnPurpose::Recall),
    Some(AssistantTurnPurpose::Execute),
    Some(AssistantTurnPurpose::FollowUp),
];
/// The strictest one comes first.
const RESTRICTIONS: [Option<AssistantTurnRestriction>; 4] = [
    None,
    Some(AssistantTurnRestriction::DiscussOnly),
    Some(AssistantTurnRestriction::NoTools),
    Some(AssistantTurnRestriction::ReadOnly),
];

/// What the owner chose for the messages of this conversation. The host
/// decides what it applies.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TurnChoice {
    pub purpose: Option<AssistantTurnPurpose>,
    pub restriction: Option<AssistantTurnRestriction>,
}

impl TurnChoice {
    fn is_default(self) -> bool {
        self == Self::default()
    }

    fn text(self) -> String {
        let language = current_language();
        tr_args(
            "personal.turn_choice",
            "Purpose: {purpose} · Restriction: {restriction}",
            &[
                ("purpose", purpose_text(language, self.purpose)),
                (
                    "restriction",
                    chat_settings::restriction(language, self.restriction),
                ),
            ],
        )
    }
}

/// Name of a purpose. `None` lets the local rules of the host choose.
#[must_use]
pub fn purpose_text(language: UiLanguage, purpose: Option<AssistantTurnPurpose>) -> &'static str {
    let (key, english) = match purpose {
        Some(AssistantTurnPurpose::Research) => ("personal.purpose_research", "Research"),
        Some(AssistantTurnPurpose::Recall) => ("personal.purpose_recall", "Recall earlier things"),
        Some(AssistantTurnPurpose::Execute) => ("personal.purpose_execute", "Get something done"),
        Some(AssistantTurnPurpose::FollowUp) => ("personal.purpose_follow_up", "Continue a topic"),
        Some(AssistantTurnPurpose::Setup) => ("uia_setup_steps.question", "Setup question"),
        other => return chat_settings::purpose(language, other),
    };
    tr_for(language, key, english)
}

/// What the host reported as applied to one reply. Without a report the
/// caller shows nothing.
#[must_use]
pub fn applied_text(language: UiLanguage, turn: &AssistantEffectiveTurn) -> String {
    let purposes: Vec<_> = turn
        .purposes
        .iter()
        .map(|purpose| purpose_text(language, Some(*purpose)))
        .collect();
    let mut applied = purposes.join(", ");
    if let Some(restriction) = turn.restriction {
        applied.push_str(" · ");
        applied.push_str(chat_settings::restriction(language, Some(restriction)));
    }
    tr_args_for(
        language,
        "personal.turn_applied",
        "Applied: {turn}",
        &[("turn", &applied)],
    )
}

/// The sources of the tools of one reply. A caller without a report shows
/// nothing, because unknown does not mean that no tool was used.
#[must_use]
pub fn used_tools_text(language: UiLanguage, used: &[AssistantUsedTool]) -> String {
    let names: Vec<String> = used
        .iter()
        .map(|used| {
            let (key, english) = match used.tool {
                AssistantUsedToolKind::Peer => ("uia_used_tools.peer", "another assistant"),
                AssistantUsedToolKind::Investigation => {
                    ("uia_used_tools.investigation", "diagnosis")
                }
                AssistantUsedToolKind::Status => ("uia_used_tools.status", "own work"),
                AssistantUsedToolKind::Sessions => ("uia_used_tools.sessions", "sessions"),
                AssistantUsedToolKind::Web => ("uia_used_tools.web", "web page"),
                AssistantUsedToolKind::Work => ("uia_used_tools.work", "background work"),
                AssistantUsedToolKind::Proposals => ("uia_used_tools.proposals", "proposal"),
            };
            let name = tr_for(language, key, english);
            match used.outcome {
                AssistantUsedToolOutcome::Done => name.to_owned(),
                AssistantUsedToolOutcome::Refused => tr_args_for(
                    language,
                    "uia_used_tools.refused",
                    "{tool} (refused)",
                    &[("tool", name)],
                ),
                AssistantUsedToolOutcome::Unknown => tr_args_for(
                    language,
                    "uia_used_tools.unknown",
                    "{tool} (outcome unknown)",
                    &[("tool", name)],
                ),
            }
        })
        .collect();
    tr_args_for(
        language,
        "uia_used_tools.line",
        "Tools: {tools}",
        &[("tools", &names.join(", "))],
    )
}

/// The option after the current one, or the first one at the end.
fn following<T: Copy + PartialEq>(options: &[T], current: T) -> T {
    options
        .iter()
        .skip_while(|option| **option != current)
        .nth(1)
        .or_else(|| options.first())
        .copied()
        .unwrap_or(current)
}

/// Typed inputs only. The driver validates every request against the live
/// selection and the exact reviewed snapshot or offer. No transport authority
/// is carried by a menu item.
#[derive(Clone)]
pub enum Command {
    Open,
    Inbox,
    MarkRead {
        review: String,
    },
    Directory,
    Select {
        instance: String,
        review: String,
    },
    Latest,
    Older,
    Continue(usize),
    Submit {
        text: Zeroizing<String>,
        review: String,
    },
    /// Attaches one shown fact to the next message or removes it. Handled
    /// here, never sent.
    PickFact(FactPick),
    /// One message with facts. The driver reads each fact again before it
    /// sends.
    SubmitWithFacts {
        text: Zeroizing<String>,
        facts: Vec<FactPick>,
        review: String,
    },
    /// One message with a chosen purpose or restriction. The driver sends it
    /// only to a server that applies the choice, and never without it.
    /// `facts` may be empty.
    SubmitChosen {
        text: Zeroizing<String>,
        facts: Vec<FactPick>,
        choice: TurnChoice,
        review: String,
    },
    Settings,
    Setup,
    /// One new local check of a shown setup step.
    SetupRecheck {
        step: AssistantSetupStepId,
    },
    /// Puts /setup before the unsent text of this conversation and opens it.
    /// Handled here, never sent.
    AskSetup,
    Notebook(NotebookCommand),
    SuggestNote {
        item: String,
        review: String,
        confirm: Option<String>,
    },
    EditNote(NoteEditor),
    Apply {
        index: usize,
        review: String,
    },
    Capabilities,
    Assigned,
    Endpoints {
        review: Option<String>,
    },
    Learning {
        action: harw_protocol::uia::AssistantLearningAction,
        deadline: Option<Instant>,
    },
    Memory {
        action: harw_protocol::uia::AssistantMemoryAction,
        review: Option<String>,
    },
    Planning {
        action: harw_protocol::uia::AssistantPlanningAction,
        review: Option<String>,
    },
    Scheduling {
        action: harw_protocol::uia::AssistantSchedulingAction,
        review: Option<String>,
        source: Option<ReminderSource>,
    },
    Automation {
        action: harw_protocol::uia::AssistantAutomationAction,
        review: Option<String>,
        source: Option<ReminderSource>,
    },
    Outreach {
        action: harw_protocol::uia::AssistantOutreachAction,
        review: Option<String>,
    },
    Persona,
    Lifecycle,
    Transition {
        pause: bool,
        review: String,
    },
    Receipt,
    Acknowledge {
        review: String,
    },
    Activity,
    FollowActivity {
        review: String,
        enable: bool,
    },
    Preview,
    Confirm {
        review: String,
    },
    WithdrawSelection {
        review: String,
    },
    /// Lists the configured servers. Only offered by a driver that manages
    /// several servers.
    Servers,
    /// Opens one server from exactly the reviewed list. Only offered by a
    /// driver that manages several servers.
    Server {
        alias: String,
        review: String,
    },
    /// One separately mounted function with its own typed inputs. The driver
    /// offers and accepts it only while the host provides the function.
    Domain(slots::Domain),
}

/// Supplies the driver for the Assistant pane. The TUI has no route of its own.
pub trait AssistantConnector: Send + Sync {
    /// Starts one independent driver. It ends when either channel closes.
    ///
    /// # Errors
    /// Returns display text if no driver could be started.
    fn open(
        &self,
        commands: Receiver<Command>,
        views: Sender<Result<View, String>>,
    ) -> Result<(), String>;

    /// Local document selection for the composer, if this client offers it.
    fn reader(&self) -> Option<DocumentReader> {
        None
    }

    /// Local conversations of this device. They never use the driver.
    fn local(&self) -> Option<Arc<dyn super::local::LocalConnector>> {
        None
    }
}

/// One visible, selectable row.
pub struct OptionRow {
    pub label: String,
    pub command: Command,
    /// Require a separate, deliberate keypress after showing the exact target.
    pub confirmation: Option<String>,
}

/// One stream per foreground view. Dropping that view drops its receiver.
/// No activity update is allowed to replace a message, prompt or draft.
#[derive(Clone)]
pub enum ActivityUpdate {
    Checking,
    Status { line: String, valid_until: Instant },
    Unavailable,
    Revoked,
}

/// Provisional reply beside a view. It never becomes part of the transcript.
pub struct LiveView {
    pub updates: tokio::sync::watch::Receiver<LiveUpdate>,
    /// The view of an own running send. The next view reports its result.
    pub sending: bool,
}

/// A replace-only projection. No previous assistant's messages survive an
/// authority failure, a directory change or a failed refresh.
#[derive(Default)]
pub struct View {
    pub title: String,
    pub subtitle: String,
    /// Confirmed display name of the selected assistant. `None` in a chooser
    /// or after an error.
    pub assistant: Option<String>,
    /// ID of the active named conversation. `None` is the main one.
    pub conversation: Option<String>,
    /// The host offers several conversations.
    pub threads: bool,
    pub rows: Vec<String>,
    pub options: Vec<OptionRow>,
    /// Complete visible conversation items only. No notebook request occurs
    /// until the user picks one and explicitly requests its preview.
    pub note_choices: Vec<OptionRow>,
    pub status: String,
    pub older: bool,
    /// Exact local state a user can choose to remove.
    pub removal_review: Option<String>,
    /// Present only on the latest page of a currently writable conversation.
    pub submit_review: Option<String>,
    /// Where files of the next message would go. The server confirmed it.
    pub file_offer: Option<attachments::FileOffer>,
    /// A message with files that was certainly not accepted, as it was.
    pub returned: Option<attachments::Message>,
    /// Nothing was sent because a picked fact changed. Keeps the typed text.
    pub recall_refused: bool,
    /// Nothing was sent because the server does not apply the choice. Keeps
    /// the typed text.
    pub choice_refused: bool,
    /// Allows background refresh of this page while the composer is empty.
    pub latest: bool,
    /// Optional, independent live status for the selected private job.
    pub activity: Option<tokio::sync::watch::Receiver<ActivityUpdate>>,
    /// Live text of the running reply, if the host offers it.
    pub live: Option<LiveView>,
    /// Opens the dialog that creates or changes a project of this assistant.
    pub projects: Option<projects::Manager>,
    /// Conservative deadline measured before the authenticated request.
    pub valid_until: Option<Instant>,
    /// Retained independent operator visit. A stale or retired source
    /// withdraws its entire advisory projection, including menu actions.
    pub current_visit: Option<Box<dyn Fn() -> bool + Send>>,
}

impl View {
    #[must_use]
    pub fn expired(&self) -> bool {
        self.valid_until
            .is_some_and(|until| Instant::now() >= until)
            || self
                .current_visit
                .as_ref()
                .is_some_and(|current| !current())
    }

    /// Human-readable equivalent for the CLI. Escape control characters in
    /// every field, including message bodies supplied by authorized peers.
    #[must_use]
    pub fn text(&self) -> String {
        let options = self.options.iter().map(|row| row.label.as_str());
        [self.title.as_str(), self.subtitle.as_str()]
            .into_iter()
            .chain(self.rows.iter().map(String::as_str))
            .chain(options)
            .chain([self.status.as_str()])
            .filter(|value| !value.is_empty())
            .map(clean)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Overwrite a retired projection. `View` itself has no `Drop`, because its
/// fields are moved out in several places.
fn wipe(view: &mut View) {
    view.title.zeroize();
    view.subtitle.zeroize();
    view.assistant.zeroize();
    view.conversation.zeroize();
    view.threads = false;
    view.status.zeroize();
    view.rows.zeroize();
    for row in view.options.iter_mut().chain(&mut view.note_choices) {
        row.label.zeroize();
        row.confirmation.zeroize();
    }
    view.options.clear();
    view.note_choices.clear();
    view.file_offer = None;
    view.returned = None;
    // Also ends the connection it came with.
    view.projects = None;
}

/// One line without control and direction characters, for text of others.
#[must_use]
pub fn single_line(value: &str) -> String {
    clean(value).replace('\n', " ")
}

pub(crate) fn clean(value: &str) -> String {
    value.chars().map(display_char).collect()
}

fn display_char(ch: char) -> char {
    match ch {
        '\n' => '\n',
        '\t' => ' ',
        '\u{061c}'
        | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}'
        | '\u{feff}' => '�',
        other if other.is_control() => '�',
        other => other,
    }
}

/// Text of a message with facts or a choice until the driver has decided about
/// it.
#[derive(Default)]
struct Parked {
    text: Zeroizing<String>,
    /// The text contains a document and needs its review again.
    document: bool,
    /// The only assistant whose composer may get the text back.
    assistant: Option<Zeroizing<String>>,
    /// The only conversation of this assistant that may get it back.
    conversation: Option<String>,
    /// The choice was refused, not a fact.
    choice: bool,
}

/// What waits in a conversation while another one is on display.
#[derive(Default)]
struct Composer {
    draft: Zeroizing<String>,
    cursor: usize,
    /// The draft contains a document and needs its review again.
    document: bool,
    facts: Vec<FactPick>,
    files: Vec<attachments::LocalFile>,
    choice: TurnChoice,
}

#[derive(Default)]
struct Screen {
    view: View,
    /// Cleaned, single-line name for the pane header. It also survives the
    /// wait for the next view of the same assistant.
    assistant: Option<String>,
    /// The view is the one built here for an error.
    failed: bool,
    waiting: bool,
    selected: usize,
    focus_changed: bool,
    confirmation: Option<(String, Command)>,
    scroll: usize,
    maximum: usize,
    page_step: usize,
    reviewed_end: bool,
    activity: Option<ActivityUpdate>,
    /// Provisional text, wiped with its last holder.
    live: Option<LiveUpdate>,
    draft: Zeroizing<String>,
    editor: Option<NoteEditor>,
    reader: Option<DocumentReader>,
    picker: Option<documents::Picker>,
    document: bool,
    cursor: usize,
    hint: String,
    /// Facts for the next message of this assistant.
    facts: Vec<FactPick>,
    /// Checked files for the next message of this assistant.
    files: Vec<attachments::LocalFile>,
    file_at: usize,
    /// A returned message with files until a view can take it.
    returned: Option<attachments::Message>,
    parked: Parked,
    /// The request on its way is a message with facts or a choice.
    asked: bool,
    /// Stays for the whole conversation and is always on display.
    choice: TurnChoice,
    /// The only assistant the choice belongs to. It outlives an error view,
    /// after which unsent text can come back.
    chosen_for: Option<Zeroizing<String>>,
    /// The named conversation of the last view of this assistant.
    conversation: Option<String>,
    /// Unsent parts of the conversations of this assistant only.
    resting: HashMap<Option<String>, Composer>,
    /// This client can open local conversations.
    local: bool,
}

impl Screen {
    fn request(&mut self, command: Command, sender: &Sender<Command>) -> Result<(), String> {
        // These requests may lead to another assistant.
        let leaves = matches!(
            &command,
            Command::Directory
                | Command::Servers
                | Command::Server { .. }
                | Command::Select { .. }
                | Command::WithdrawSelection { .. }
        );
        // Comes back whole with its view if it was certainly not accepted.
        let with_files = matches!(
            &command,
            Command::Domain(Domain::Attachments(attachments::Action::Send(_)))
        );
        let sent = match &command {
            Command::SubmitWithFacts { text, .. } | Command::SubmitChosen { text, .. } => {
                Some(Parked {
                    text: text.clone(),
                    document: self.document,
                    assistant: self.assistant.clone().map(Zeroizing::new),
                    conversation: self.conversation.clone(),
                    choice: false,
                })
            }
            _ => None,
        };
        // The text of an open editor belongs to its request.
        let rests = matches!(
            &command,
            Command::Domain(Domain::Threads(_) | Domain::Projects(_))
        ) && self.editor.is_none();
        match sender.try_send(command) {
            Ok(()) => {}
            // A stop or withdraw is still on its way to the driver.
            Err(TrySendError::Full(command)) => {
                if let Command::Submit { text, .. }
                | Command::SubmitWithFacts { text, .. }
                | Command::SubmitChosen { text, .. } = command
                {
                    self.cursor = text.len();
                    self.draft = text;
                } else if let Command::Domain(Domain::Attachments(attachments::Action::Send(
                    message,
                ))) = command
                {
                    self.cursor = message.text.len();
                    self.draft = message.text;
                }
                self.hint = busy().into();
                return Ok(());
            }
            Err(TrySendError::Closed(_)) => {
                return Err(tr("personal.disconnected", "The connection closed.").into());
            }
        }
        wipe(&mut self.view);
        if leaves {
            self.assistant.zeroize();
        }
        if rests {
            self.rest_draft();
        }
        let (conversation, resting) = if leaves {
            Default::default()
        } else {
            (self.conversation.take(), std::mem::take(&mut self.resting))
        };
        // Facts belong to one message and to one assistant.
        let asked = sent.is_some() || with_files;
        let facts = if leaves || asked {
            Vec::new()
        } else {
            std::mem::take(&mut self.facts)
        };
        let (files, returned) = if leaves || asked {
            Default::default()
        } else {
            (std::mem::take(&mut self.files), self.returned.take())
        };
        let parked = match sent {
            Some(parked) => parked,
            None if leaves || with_files => Parked::default(),
            None => std::mem::take(&mut self.parked),
        };
        let (choice, chosen_for) = if leaves {
            Default::default()
        } else {
            (self.choice, self.chosen_for.take())
        };
        *self = Self {
            waiting: true,
            reader: self.reader,
            assistant: self.assistant.take(),
            facts,
            files,
            file_at: self.file_at,
            returned,
            parked,
            asked,
            choice,
            chosen_for,
            conversation,
            resting,
            ..Self::default()
        };
        Ok(())
    }

    /// Leaves the draft in its conversation until that one is written in again.
    fn rest_draft(&mut self) {
        if self.draft.is_empty() {
            return;
        }
        let rest = self.resting.entry(self.conversation.clone()).or_default();
        rest.draft = std::mem::take(&mut self.draft);
        rest.cursor = std::mem::take(&mut self.cursor);
        rest.document = std::mem::take(&mut self.document);
    }

    /// Puts /setup before the unsent text of this conversation. The next
    /// writable page shows it again. Without a result everything stays.
    fn ask_setup(&mut self) -> bool {
        let limit = self.text_limit();
        let rest = self.resting.entry(self.conversation.clone()).or_default();
        let Some(draft) = setup_question(&rest.draft, limit) else {
            return false;
        };
        rest.cursor = draft.len();
        rest.draft = draft;
        true
    }

    /// Sends a stop or withdraw and keeps the view, the text and the draft.
    fn control(&mut self, command: Command, sender: &Sender<Command>) -> Result<(), String> {
        match sender.try_send(command) {
            Ok(()) => {
                // One key press asks once. The driver reports the outcome.
                if let Some(live) = &mut self.live {
                    live.can_stop = false;
                    live.can_withdraw = false;
                }
                self.hint.clear();
                Ok(())
            }
            Err(TrySendError::Full(_)) => {
                self.hint = busy().into();
                Ok(())
            }
            Err(TrySendError::Closed(_)) => {
                Err(tr("personal.disconnected", "The connection closed.").into())
            }
        }
    }

    /// Whether an own send runs. Its composer only collects the next draft.
    fn sending(&self) -> bool {
        self.view.live.as_ref().is_some_and(|live| live.sending)
    }

    fn show(&mut self, result: Result<View, String>) {
        let failed = result.is_err();
        let mut view = result.unwrap_or_else(|error| View {
            title: tr("personal.closed", "Personal UIA · View closed").into(),
            rows: vec![error],
            status: tr(
                "personal.retry",
                "F2 Choose · F5 Reload history · Ctrl+Q Quit",
            )
            .into(),
            ..View::default()
        });
        let newest = view.latest || view.live.as_ref().is_some_and(|live| live.sending);
        let scroll = if newest { usize::MAX } else { 0 };
        let assistant = view
            .assistant
            .as_deref()
            .map(|name| clean(name).replace('\n', " "));
        let same = !failed && assistant.is_some() && assistant == self.assistant;
        // Files exist only in the main conversation and wait for it.
        let main = view.conversation.is_none();
        let (mut facts, mut files, mut returned) = if same {
            (
                std::mem::take(&mut self.facts),
                std::mem::take(&mut self.files),
                view.returned
                    .take()
                    .or_else(|| self.returned.take_if(|_| main)),
            )
        } else {
            Default::default()
        };
        let waiting = self.returned.take_if(|_| same && !main);
        // Once a send began, its text is never offered again.
        let own = !failed
            && assistant.is_some()
            && self.parked.assistant.as_deref() == assistant.as_ref();
        let refused = view.recall_refused || view.choice_refused;
        let mut parked = if own && (!self.asked || refused) {
            std::mem::take(&mut self.parked)
        } else {
            Parked::default()
        };
        parked.choice |= view.choice_refused;
        // Nothing of one assistant waits for another one.
        if assistant
            .as_ref()
            .is_some_and(|name| self.chosen_for.as_deref() != Some(name))
        {
            self.resting.clear();
            self.conversation.clone_from(&view.conversation);
        }
        // A view without a name decides nothing about the choice.
        let (mut choice, chosen_for) = match &assistant {
            Some(name) if self.chosen_for.as_deref() != Some(name) => {
                (TurnChoice::default(), Some(Zeroizing::new(name.clone())))
            }
            _ => (self.choice, self.chosen_for.take()),
        };
        // An error names no conversation and changes none.
        let conversation = if assistant.is_some() {
            view.conversation.clone()
        } else {
            self.conversation.clone()
        };
        if conversation != self.conversation {
            self.rest_draft();
            let rest = self.resting.entry(self.conversation.take()).or_default();
            rest.facts = facts;
            rest.files = files;
            rest.choice = choice;
            let next = self.resting.entry(conversation.clone()).or_default();
            facts = std::mem::take(&mut next.facts);
            files = std::mem::take(&mut next.files);
            choice = std::mem::take(&mut next.choice);
        }
        // A draft typed during a send stays with this conversation only. An
        // upload shows one more view before the send itself.
        let sends = view.live.as_ref().is_some_and(|live| live.sending);
        let keep = self.sending() && (view.submit_review.is_some() || sends) && same;
        let mut document = false;
        let mut hint = String::new();
        let unsent = returned.take_if(|_| view.submit_review.is_some());
        let (draft, cursor) = if let Some(message) = unsent {
            // It returns whole. Text typed meanwhile follows it.
            let mut text = message.text;
            if keep && !self.draft.is_empty() {
                text.push_str("\n\n");
                text.push_str(&self.draft);
            }
            facts = message.facts;
            files = message.files;
            choice = message.choice;
            document = message.document;
            let cursor = text.len();
            (text, cursor)
        } else if keep && !self.draft.is_empty() {
            (std::mem::take(&mut self.draft), self.cursor)
        } else if view.submit_review.is_some()
            && !parked.text.is_empty()
            && parked.conversation == conversation
        {
            let unsent = std::mem::take(&mut parked);
            document = unsent.document;
            // The facts are gone. Another Enter would send without them.
            hint = if unsent.choice {
                choice_refused()
            } else {
                recall_gone()
            }
            .into();
            let cursor = unsent.text.len();
            (unsent.text, cursor)
        } else if view.submit_review.is_some()
            && let Some(rest) = self.resting.get_mut(&conversation)
            && !rest.draft.is_empty()
        {
            document = std::mem::take(&mut rest.document);
            (
                std::mem::take(&mut rest.draft),
                std::mem::take(&mut rest.cursor),
            )
        } else {
            Default::default()
        };
        wipe(&mut self.view);
        self.assistant.zeroize();
        *self = Self {
            view,
            assistant,
            failed,
            scroll,
            draft,
            document,
            cursor,
            hint,
            reader: self.reader,
            facts,
            files,
            file_at: self.file_at,
            returned: returned.or(waiting),
            parked,
            choice,
            chosen_for,
            conversation,
            resting: std::mem::take(&mut self.resting),
            ..Self::default()
        };
    }

    /// Closes a view that ran out here. Text that was certainly not sent
    /// waits for the next view, unless its source withdrew the view.
    fn expire(&mut self) {
        let withdrawn = self
            .view
            .current_visit
            .as_ref()
            .is_some_and(|current| !current());
        let parked = std::mem::take(&mut self.parked);
        self.show(Err(
            tr("personal.expired", "View expired. Open it again.").into()
        ));
        if withdrawn {
            self.resting.clear();
        } else {
            self.parked = parked;
        }
    }

    /// A hard revocation ends this selection, unlike a recoverable read
    /// error. No draft may come back on a later same-name selection. Keep
    /// the localized reason in the header, outside the retired transcript.
    fn revoke_view(&mut self) {
        self.show(Err(
            tr("personal.expired", "View expired. Open it again.").into()
        ));
        self.view.subtitle = self.view.rows.pop().unwrap_or_default();
        self.resting.clear();
        self.chosen_for = None;
        self.choice = TurnChoice::default();
        self.conversation.zeroize();
    }

    fn read_activity(&mut self) -> bool {
        let Some(channel) = &mut self.view.activity else {
            return false;
        };
        let expired = matches!(&self.activity, Some(ActivityUpdate::Status { valid_until, .. }) if Instant::now() >= *valid_until);
        let closed = match channel.has_changed() {
            Ok(false) if !expired && self.activity.is_some() => return false,
            Ok(_) => false,
            Err(_) => true,
        };
        let update = channel.borrow_and_update().clone();
        if matches!(update, ActivityUpdate::Revoked) {
            self.revoke_view();
            return true;
        }
        let expired = matches!(&update, ActivityUpdate::Status { valid_until, .. } if Instant::now() >= *valid_until);
        if closed {
            self.view.activity = None;
        }
        self.activity = Some(if closed || expired {
            ActivityUpdate::Unavailable
        } else {
            update
        });
        true
    }

    /// Adopts the newest live state. A closed stream keeps no text.
    fn read_live(&mut self) -> bool {
        let Some(stream) = &mut self.view.live else {
            return false;
        };
        let closed = match stream.updates.has_changed() {
            Ok(false) if self.live.is_some() => return false,
            Ok(_) => false,
            Err(_) => true,
        };
        let mut update = stream.updates.borrow_and_update().clone();
        if update.phase == LivePhase::Revoked {
            self.revoke_view();
            return true;
        }
        if closed {
            let silent = self
                .live
                .as_ref()
                .is_some_and(|live| live.phase == LivePhase::Idle && live.turn.is_none());
            if !stream.sending {
                self.view.live = None;
            } else if silent {
                return false;
            }
            update = LiveUpdate::default();
        }
        // Follow the end of the text only for a reader who is already there.
        if self.confirmation.is_none() && self.scroll >= self.maximum {
            self.scroll = usize::MAX;
        }
        self.live = Some(update);
        true
    }

    /// Whether a live reply ended and nothing here would be lost by loading
    /// the saved history.
    fn wants_history(&self) -> bool {
        !self.waiting
            && !self.sending()
            && self.view.latest
            && self.draft.is_empty()
            && self.confirmation.is_none()
            && self.picker.is_none()
            && self.editor.is_none()
            && self.live.as_ref().is_some_and(|live| {
                matches!(
                    live.phase,
                    LivePhase::Saved | LivePhase::Stopped | LivePhase::Failed | LivePhase::Reload
                )
            })
    }

    /// The one control the live view offers now.
    fn live_control(&mut self) -> Option<Command> {
        let live = self.live.as_ref();
        let action = if live.is_some_and(|live| live.can_withdraw) {
            Some(LiveAction::Withdraw)
        } else {
            live.filter(|live| live.can_stop)
                .and_then(|live| live.turn)
                .map(|turn| LiveAction::Stop { turn })
        };
        if action.is_none() {
            self.hint = tr("uia_live.not_running", "This reply is no longer running.").into();
        }
        action.map(|action| Command::Domain(Domain::Live(action)))
    }

    fn insert(&mut self, value: &str) {
        if let Some(picker) = &mut self.picker {
            picker.insert(value);
            return;
        }
        if (self.view.submit_review.is_none() && self.editor.is_none() && !self.sending())
            || self.confirmation.is_some()
        {
            return;
        }
        let limit = self
            .editor
            .as_ref()
            .map_or_else(|| self.text_limit(), NoteEditor::limit);
        if value.len() > limit.saturating_sub(self.draft.len())
            || value
                .chars()
                .any(|ch| ch.is_control() && !matches!(ch, '\r' | '\n' | '\t'))
        {
            self.hint = limited(limit);
            return;
        }
        let value = Zeroizing::new(value.replace("\r\n", "\n").replace('\r', "\n"));
        self.draft.insert_str(self.cursor, &value);
        self.cursor += value.len();
        self.hint.clear();
    }

    fn before(&self) -> usize {
        self.draft[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(at, _)| at)
    }

    fn after(&self) -> usize {
        self.cursor
            + self.draft[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    /// Attaches the fact, removes it again or takes the version just shown.
    fn pick(&mut self, pick: FactPick) {
        if pick.row.project || !pick.row.inference {
            self.hint = tr("personal.recall_denied", "Not approved for the assistant").into();
            return;
        }
        if Instant::now() >= pick.until {
            self.hint = recall_gone().into();
            return;
        }
        // Facts of an earlier approval never travel with a current one.
        if self
            .facts
            .iter()
            .any(|other| other.context != pick.context || other.sharing != pick.sharing)
        {
            self.facts.clear();
        }
        if let Some(index) = self.facts.iter().position(|other| other.names(&pick.row)) {
            if self.facts[index].row == pick.row {
                self.facts.remove(index);
            } else {
                self.facts[index] = pick;
            }
        } else if self.facts.len() >= MAX_FACTS {
            self.hint = tr_args(
                "personal.recall_full",
                "Up to {max} memories per message",
                &[("max", &MAX_FACTS.to_string())],
            );
            return;
        } else {
            self.facts.push(pick);
        }
        self.hint.clear();
    }

    /// Bytes that the names of the attached facts take from the message.
    fn prefix_bytes(&self) -> usize {
        if self.facts.is_empty() {
            return 0;
        }
        let names: usize = self
            .facts
            .iter()
            .map(|pick| pick.row.space.len() + 1 + pick.row.fact.len())
            .sum();
        RECALL_DIRECTIVE.len() + names + (self.facts.len() - 1) + 1
    }

    fn text_limit(&self) -> usize {
        MAX_ASSISTANT_SUBMIT_TEXT_BYTES.saturating_sub(self.prefix_bytes())
    }

    /// The message together with the attached facts and the choice, or a hint
    /// why not.
    fn outgoing(&mut self, text: &str, review: &str) -> Option<Command> {
        if text.trim() == SETUP_DIRECTIVE {
            self.hint = tr(
                "uia_setup_steps.question_empty",
                "Write your question after /setup.",
            )
            .into();
            return None;
        }
        let attached = !self.facts.is_empty();
        if attached && text.trim_start().starts_with('/') {
            self.hint = tr(
                "personal.recall_command",
                "Remove the attached memories before you send a command that starts with /.",
            )
            .into();
            return None;
        }
        let limit = self.text_limit();
        if attached && text.len() > limit {
            self.hint = limited(limit);
            return None;
        }
        if !self.files.is_empty() {
            return Some(self.file_message(text, review));
        }
        let text = Zeroizing::new(text.to_owned());
        let review = review.to_owned();
        Some(if !self.choice.is_default() {
            Command::SubmitChosen {
                text,
                facts: self.facts.clone(),
                choice: self.choice,
                review,
            }
        } else if attached {
            Command::SubmitWithFacts {
                text,
                facts: self.facts.clone(),
                review,
            }
        } else {
            Command::Submit { text, review }
        })
    }

    /// Title and one numbered line for each attached fact.
    fn fact_names(&self) -> Vec<String> {
        let title = tr("personal.recall_attached", "Memories for the next message");
        let rows = self.facts.iter().enumerate().map(|(index, pick)| {
            let row = &pick.row;
            clean(&format!(
                "[{}] {} / {} · v{}",
                index + 1,
                row.space,
                row.fact,
                row.revision
            ))
        });
        std::iter::once(title.to_owned()).chain(rows).collect()
    }

    /// The choice for the next message and the attached facts above the
    /// composer. The choice is on display with every message composer.
    pub(super) fn fact_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if self.waiting {
            return lines;
        }
        if self.editor.is_none() && (self.view.submit_review.is_some() || self.sending()) {
            let keys = tr("personal.turn_keys", "Alt+P Purpose · Alt+R Restriction");
            let mut line = format!("{} · {keys}", self.choice.text());
            if self.view.threads {
                line.push_str(" · ");
                line.push_str(tr("uia_threads.key", "Alt+T Conversations"));
            }
            lines.push(line);
        }
        if self.local && self.editor.is_none() {
            lines.push(super::local::entry(current_language()).into());
        }
        if !self.facts.is_empty() {
            lines.extend(self.fact_names());
            lines.push(tr("personal.recall_keys", "Alt+1–8 Remove a memory").into());
        }
        lines.extend(self.file_lines());
        lines
    }

    /// Removes every fact once one approval ended. A partial set would be
    /// another message than the one on display.
    fn expire_facts(&mut self) -> bool {
        let now = Instant::now();
        // The next view would remove the hint.
        if self.waiting || self.facts.iter().all(|pick| now < pick.until) {
            return false;
        }
        self.facts.clear();
        let attached = match &self.confirmation {
            Some((_, Command::SubmitWithFacts { .. })) => true,
            Some((_, Command::SubmitChosen { facts, .. })) => !facts.is_empty(),
            Some((_, Command::Domain(Domain::Attachments(attachments::Action::Send(message))))) => {
                !message.facts.is_empty()
            }
            _ => false,
        };
        if attached {
            self.confirmation = None;
        }
        self.hint = recall_gone().into();
        true
    }

    fn confirm(&mut self, prompt: String, command: Command) {
        // Every prepared message passes here. The owner confirms its text
        // together with the attached facts and the choice.
        let (prompt, command) = match command {
            Command::Submit { text, review } => {
                let Some(command) = self.outgoing(&text, &review) else {
                    return;
                };
                let mut prompt = prompt;
                if !self.facts.is_empty() {
                    prompt.push_str("\n\n");
                    prompt.push_str(&self.fact_names().join("\n"));
                }
                if !self.choice.is_default() {
                    prompt.push_str("\n\n");
                    prompt.push_str(&self.choice.text());
                }
                if !self.files.is_empty() {
                    prompt.push_str("\n\n");
                    prompt.push_str(&self.file_lines().join("\n"));
                }
                (prompt, command)
            }
            command => (prompt, command),
        };
        self.confirmation = Some((prompt, command));
        self.scroll = 0;
        // The renderer must measure the actual prompt and viewport before
        // a confirmation key can authorize this action.
        self.maximum = usize::MAX;
        self.reviewed_end = false;
    }

    fn key(&mut self, key: KeyEvent) -> Option<Command> {
        if self.waiting || self.view.expired() || key.kind == KeyEventKind::Release {
            return None;
        }
        if self.picker.is_some() {
            self.document_key(key);
            return None;
        }
        let page_step = self.page_step.max(1);
        if self.confirmation.is_some() {
            let step = if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                page_step
            } else {
                1
            };
            match key.code {
                KeyCode::PageUp | KeyCode::Up => {
                    self.scroll = self.scroll.saturating_sub(step);
                    return None;
                }
                KeyCode::PageDown | KeyCode::Down => {
                    self.scroll = self.scroll.saturating_add(step).min(self.maximum);
                    return None;
                }
                KeyCode::Char('y' | 'Y') if !self.reviewed_end || self.scroll < self.maximum => {
                    return None;
                }
                _ => {}
            }
            if key.kind == KeyEventKind::Press {
                let (_, command) = self.confirmation.take()?;
                if matches!(key.code, KeyCode::Char('y' | 'Y'))
                    && (key.modifiers - KeyModifiers::SHIFT).is_empty()
                {
                    return Some(command);
                }
            }
            return None;
        }
        if key.code == KeyCode::Char('x')
            && key.modifiers == KeyModifiers::CONTROL
            && self.view.live.is_some()
            && self.editor.is_none()
        {
            if key.kind == KeyEventKind::Press {
                return self.live_control();
            }
            return None;
        }
        if self.sending() && !edits_draft(key, self.draft.is_empty()) {
            self.hint = tr(
                "uia_live.draft_kept",
                "Your draft stays here until the reply has ended.",
            )
            .into();
            return None;
        }
        if self.file_key(key) {
            return None;
        }
        let count = self.view.options.len();
        self.focus_changed = matches!(key.code, KeyCode::Up | KeyCode::Down);
        let plain = (key.modifiers - KeyModifiers::SHIFT).is_empty();
        match key.code {
            KeyCode::Char('s')
                if key.modifiers == KeyModifiers::CONTROL
                    && key.kind == KeyEventKind::Press
                    && self.editor.is_none()
                    && self.draft.is_empty()
                    && !self.view.note_choices.is_empty() =>
            {
                self.view.options = std::mem::take(&mut self.view.note_choices);
                self.view.status = tr(
                    "personal.suggestion_pick_hint",
                    "↑↓ Choose a complete message · Enter Preview · F5 Return",
                )
                .into();
                self.view.rows.clear();
                self.view.submit_review = None;
                self.view.older = false;
                self.view.latest = false;
                self.selected = 0;
                self.scroll = 0;
                self.hint.clear();
            }
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(page_step),
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_add(page_step).min(self.maximum)
            }
            KeyCode::Up if count > 0 => self.selected = (self.selected + count - 1) % count,
            KeyCode::Down if count > 0 => self.selected = (self.selected + 1) % count,
            KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down => self.scroll = self.scroll.saturating_add(1).min(self.maximum),
            KeyCode::Left => self.cursor = self.before(),
            KeyCode::Right => self.cursor = self.after(),
            KeyCode::Backspace => {
                let from = self.before();
                self.draft.replace_range(from..self.cursor, "");
                self.cursor = from;
            }
            KeyCode::Char('d')
                if key.modifiers == KeyModifiers::CONTROL
                    && (self.editor.is_some() || !self.draft.is_empty()) =>
            {
                let to = self.after();
                self.draft.replace_range(self.cursor..to, "");
            }
            KeyCode::Delete => {
                let to = self.after();
                self.draft.replace_range(self.cursor..to, "");
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.draft.len(),
            KeyCode::Enter if key.modifiers == KeyModifiers::SHIFT => self.insert("\n"),
            KeyCode::Char('j') if key.modifiers == KeyModifiers::CONTROL => self.insert("\n"),
            KeyCode::Enter if self.editor.is_some() && key.kind == KeyEventKind::Press => {
                return self.review_note();
            }
            KeyCode::Char('a')
                if key.modifiers == KeyModifiers::CONTROL
                    && key.kind == KeyEventKind::Press
                    && (self.reader.is_some() || self.view.file_offer.is_some())
                    && self.view.submit_review.is_some()
                    && self.editor.is_none() =>
            {
                self.picker = Some(documents::Picker::new(self.view.file_offer.is_some()));
                self.hint.clear();
            }
            KeyCode::Enter if !self.draft.trim().is_empty() && key.kind == KeyEventKind::Press => {
                if self.document {
                    self.review_document();
                    return None;
                }
                let review = self.view.submit_review.clone()?;
                let text = self.draft.clone();
                let command = self.outgoing(&text, &review)?;
                self.draft = Zeroizing::default();
                self.cursor = 0;
                return Some(command);
            }
            KeyCode::Enter if count > 0 && key.kind == KeyEventKind::Press => {
                let option = self.view.options.get(self.selected)?;
                if let Command::EditNote(editor) = &option.command {
                    self.edit_note(editor.clone());
                } else if let Command::PickFact(pick) = &option.command {
                    self.pick(pick.clone());
                } else if matches!(option.command, Command::AskSetup) {
                    if self.ask_setup() {
                        return Some(Command::Latest);
                    }
                    self.hint = tr(
                        "uia_setup_steps.question_blocked",
                        "Your unsent text starts with another command or is too long. It stays as it is.",
                    )
                    .into();
                } else if let Some(question) = &option.confirmation {
                    self.confirm(question.clone(), option.command.clone());
                } else {
                    return Some(option.command.clone());
                }
            }
            KeyCode::Char(digit @ '1'..='8')
                if key.modifiers == KeyModifiers::ALT
                    && key.kind == KeyEventKind::Press
                    && self.editor.is_none()
                    && !self.facts.is_empty() =>
            {
                let index = digit as usize - '1' as usize;
                if index < self.facts.len() {
                    self.facts.remove(index);
                    self.hint.clear();
                }
            }
            KeyCode::Char(ch @ ('p' | 'r'))
                if key.modifiers == KeyModifiers::ALT
                    && key.kind == KeyEventKind::Press
                    && self.editor.is_none()
                    && self.view.submit_review.is_some() =>
            {
                if ch == 'p' {
                    self.choice.purpose = following(&PURPOSES, self.choice.purpose);
                } else {
                    self.choice.restriction = following(&RESTRICTIONS, self.choice.restriction);
                }
                self.hint.clear();
            }
            // The draft waits in its conversation, so nothing is discarded.
            KeyCode::Char('t')
                if key.modifiers == KeyModifiers::ALT
                    && key.kind == KeyEventKind::Press
                    && self.editor.is_none()
                    && self.view.threads =>
            {
                return Some(Command::Domain(Domain::Threads(threads::Action::Open)));
            }
            KeyCode::Char(ch) if plain => self.insert(ch.encode_utf8(&mut [0; 4])),
            code if key.kind == KeyEventKind::Press => {
                let next = match code {
                    KeyCode::Char('d') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::Assigned
                    }
                    KeyCode::Char('e') if key.modifiers == KeyModifiers::CONTROL => Command::Setup,
                    KeyCode::Char('l') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::learning()
                    }
                    KeyCode::Char('r') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::memory()
                    }
                    KeyCode::Char('p') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::planning()
                    }
                    KeyCode::Char('b') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::scheduling()
                    }
                    KeyCode::Char('o') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::outreach()
                    }
                    KeyCode::Char('g') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::Endpoints { review: None }
                    }
                    KeyCode::Char('n') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::Notebook(NotebookCommand::first_page())
                    }
                    KeyCode::Char('t') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::Notebook(NotebookCommand::Scheduled {
                            offset: 0,
                            review: None,
                        })
                    }
                    KeyCode::F(1) => Command::Inbox,
                    KeyCode::F(2) => Command::Directory,
                    KeyCode::F(3) => Command::Settings,
                    KeyCode::F(4) => Command::Capabilities,
                    KeyCode::F(5) | KeyCode::Esc => Command::Latest,
                    KeyCode::F(6) if self.view.older => Command::Older,
                    KeyCode::F(7) => Command::Receipt,
                    KeyCode::F(8) => Command::Activity,
                    KeyCode::F(9) => Command::Persona,
                    KeyCode::F(10) => Command::Preview,
                    KeyCode::F(11) => Command::Lifecycle,
                    KeyCode::F(12) => {
                        self.confirm(
                            tr(
                                "personal.remove",
                                "Remove this selection and its local recovery data?",
                            )
                            .into(),
                            Command::WithdrawSelection {
                                review: self.view.removal_review.clone()?,
                            },
                        );
                        return None;
                    }
                    _ => return None,
                };
                if !self.draft.is_empty() {
                    self.confirm(
                        tr("personal.discard", "Discard the draft and switch views?").into(),
                        next,
                    );
                } else {
                    return Some(next);
                }
            }
            _ => {}
        }
        None
    }
}

fn limited(limit: usize) -> String {
    tr_args(
        "personal.limit",
        "Up to {max} bytes · No control characters",
        &[("max", &limit.to_string())],
    )
}

fn recall_gone() -> &'static str {
    tr(
        "personal.recall_gone",
        "A chosen memory is no longer available. Nothing was sent.",
    )
}

fn choice_refused() -> &'static str {
    tr(
        "personal.turn_refused",
        "Nothing was sent. This server does not apply a purpose or restriction. Set both back to send, and choose any memories again.",
    )
}

fn busy() -> &'static str {
    tr("uia_live.busy", "The previous request is still running.")
}

/// Keys that only scroll or change the draft while an own send runs.
fn edits_draft(key: KeyEvent, empty: bool) -> bool {
    match key.code {
        KeyCode::PageUp
        | KeyCode::PageDown
        | KeyCode::Up
        | KeyCode::Down
        | KeyCode::Left
        | KeyCode::Right
        | KeyCode::Home
        | KeyCode::End
        | KeyCode::Backspace
        | KeyCode::Delete => true,
        KeyCode::Enter => key.modifiers == KeyModifiers::SHIFT,
        KeyCode::Char('j') if key.modifiers == KeyModifiers::CONTROL => true,
        KeyCode::Char('d') if key.modifiers == KeyModifiers::CONTROL => !empty,
        KeyCode::Char(_) => (key.modifiers - KeyModifiers::SHIFT).is_empty(),
        _ => false,
    }
}

/// Render in the foreground while a single independent driver handles SDK
/// calls. Closing cancels the caller's outstanding future. The driver stores
/// any uncertain send identity *before* dispatch.
///
/// # Errors
/// Returns a terminal or channel failure without leaking the previous frame.
pub fn run(
    language: harw_config::UiLanguage,
    sender: Sender<Command>,
    replies: Receiver<Result<View, String>>,
) -> Result<(), String> {
    crate::i18n::with_language(language, || run_terminal(sender, replies, None, None))
}

/// Enable explicit, local document selection. Only a manually approved draft
/// uses the ordinary submit route. The document path never leaves this UI.
///
/// # Errors
/// Returns terminal or channel failures without a local path.
pub fn run_with_documents(
    language: harw_config::UiLanguage,
    sender: Sender<Command>,
    replies: Receiver<Result<View, String>>,
    reader: DocumentReader,
) -> Result<(), String> {
    crate::i18n::with_language(language, || {
        run_terminal(sender, replies, Some(reader), None)
    })
}

/// Like [`run_with_documents`], with a way to the conversations that stay on
/// this device. They share neither text nor driver with this view.
///
/// # Errors
/// Returns terminal or channel failures without a local path.
pub fn run_with_local(
    language: harw_config::UiLanguage,
    sender: Sender<Command>,
    replies: Receiver<Result<View, String>>,
    reader: DocumentReader,
    local: Arc<dyn super::local::LocalConnector>,
) -> Result<(), String> {
    crate::i18n::with_language(language, || {
        run_terminal(sender, replies, Some(reader), Some(local))
    })
}

fn run_terminal(
    sender: Sender<Command>,
    replies: Receiver<Result<View, String>>,
    reader: Option<DocumentReader>,
    local: Option<Arc<dyn super::local::LocalConnector>>,
) -> Result<(), String> {
    let terminal_error = tr(
        "personal.terminal",
        "An interactive terminal is required. You can also use ‘chat … history’.",
    );
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(terminal_error.into());
    }
    let mut guard = crate::setup::TerminalGuard::enter().map_err(|_| terminal_error)?;
    let terminal = guard.terminal();
    let mut pane = PersonalPane::open(sender, replies, reader)?.with_local(local);
    let mut dirty = true;
    loop {
        dirty |= pane.tick()?;
        if dirty {
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    pane.render(frame, area, false);
                })
                .map_err(|_| terminal_error)?;
            dirty = false;
        }
        if !event::poll(Duration::from_millis(100)).map_err(|_| terminal_error)? {
            continue;
        }
        dirty = match event::read().map_err(|_| terminal_error)? {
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
                pane.handle_event(PaneEvent::Key(key))?
            }
            Event::Paste(value) => pane.handle_event(PaneEvent::Paste(value))?,
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => pane.handle_event(PaneEvent::Wheel { up: true })?,
                MouseEventKind::ScrollDown => pane.handle_event(PaneEvent::Wheel { up: false })?,
                _ => false,
            },
            Event::Resize(_, _) => true,
            _ => false,
        };
    }
}

/// Smallest area in which a prompt can be reviewed at all.
pub(super) fn usable(width: u16, height: u16) -> bool {
    width >= 18 && height >= 10
}

/// One input for the pane, independent of the surrounding event loop.
pub(crate) enum PaneEvent {
    Key(KeyEvent),
    Paste(String),
    Wheel { up: bool },
}

/// What the pane currently shows, for its header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PaneMode {
    Waiting,
    Choose,
    Conversation,
    ReadOnly,
    View,
    Closed,
    /// Local conversations cover the hosted view.
    Local,
}

/// The complete personal view without a terminal of its own. `harw uia chat`
/// and the Assistant pane of the chat TUI drive the same state.
pub(crate) struct PersonalPane {
    screen: Screen,
    sender: Sender<Command>,
    replies: Receiver<Result<View, String>>,
    loaded: Instant,
    /// Last history read caused by a live reply.
    reloaded: Option<Instant>,
    usable: bool,
    local: Option<Arc<dyn super::local::LocalConnector>>,
    /// Open local conversations. The hosted view rests underneath.
    visit: Option<super::local::LocalPane>,
    /// The open project dialog. The hosted view rests underneath.
    desk: Option<projects::Desk>,
    /// A project change whose dialog was closed before it ended.
    running: Option<projects::Running>,
    /// How that change ended, until a view can show it.
    notice: Option<String>,
}

impl PersonalPane {
    /// Requests the first view.
    ///
    /// # Errors
    /// Returns display text if the driver is already gone.
    pub(crate) fn open(
        sender: Sender<Command>,
        replies: Receiver<Result<View, String>>,
        reader: Option<DocumentReader>,
    ) -> Result<Self, String> {
        let mut screen = Screen {
            reader,
            ..Screen::default()
        };
        screen.request(Command::Open, &sender)?;
        Ok(Self {
            screen,
            sender,
            replies,
            loaded: Instant::now(),
            reloaded: None,
            usable: false,
            local: None,
            visit: None,
            desk: None,
            running: None,
            notice: None,
        })
    }

    /// Offers the conversations that stay on this device.
    pub(crate) fn with_local(
        mut self,
        local: Option<Arc<dyn super::local::LocalConnector>>,
    ) -> Self {
        self.screen.local = local.is_some();
        self.local = local;
        self
    }

    /// Takes over a reply, the job status and all deadlines. Returns whether
    /// the pane has to be drawn again.
    ///
    /// # Errors
    /// Returns display text once the driver is gone.
    pub(crate) fn tick(&mut self) -> Result<bool, String> {
        if let Some(visit) = &mut self.visit {
            return Ok(visit.tick());
        }
        if let Some(desk) = &mut self.desk {
            let dirty = desk.tick();
            // Only how a change ends is still worth seeing without the driver.
            if self.sender.is_closed() && !desk.busy() {
                self.desk = None;
                return Err(tr("personal.disconnected", "The connection closed.").into());
            }
            return Ok(dirty);
        }
        if let Some(notice) = self.running.as_mut().and_then(projects::Running::poll) {
            self.running = None;
            self.notice = Some(notice);
        }
        let screen = &mut self.screen;
        let mut dirty = false;
        match self.replies.try_recv() {
            Ok(view) => {
                screen.show(view);
                self.loaded = Instant::now();
                dirty = true;
                if let Some(manager) = screen.view.projects.take() {
                    if self.running.is_none() {
                        self.desk = Some(projects::Desk::open(manager));
                        return Ok(true);
                    }
                    screen.hint = projects::still_running().into();
                }
            }
            Err(TryRecvError::Disconnected) => {
                return Err(tr("personal.disconnected", "The connection closed.").into());
            }
            Err(TryRecvError::Empty) => {}
        }
        dirty |= screen.read_activity();
        let live = screen.read_live();
        dirty |= live;
        // A running send or a growing reply is no stale view.
        if screen.sending()
            || (live
                && screen
                    .live
                    .as_ref()
                    .is_some_and(|live| live.phase == LivePhase::Writing))
        {
            self.loaded = Instant::now();
        }
        // Never keep a stale private transcript or a pending confirmation
        // visible indefinitely. The next send still rechecks the exact page.
        if screen.view.expired() {
            screen.expire();
            self.loaded = Instant::now();
            dirty = true;
        }
        dirty |= screen.expire_facts();
        // Decided here, so that a draft or an open prompt is never replaced.
        if screen.wants_history()
            && self.sender.capacity() > 0
            && self
                .reloaded
                .is_none_or(|last| last.elapsed() >= RELOAD_PAUSE)
        {
            screen.request(Command::Latest, &self.sender)?;
            self.reloaded = Some(Instant::now());
            dirty = true;
        }
        if !screen.waiting && self.loaded.elapsed() >= Duration::from_secs(60) {
            if screen.view.latest
                && screen.draft.is_empty()
                && screen.confirmation.is_none()
                && screen.picker.is_none()
            {
                screen.request(Command::Latest, &self.sender)?;
                dirty = true;
            } else if self.loaded.elapsed() >= Duration::from_secs(5 * 60) {
                screen.expire();
                self.loaded = Instant::now();
                dirty = true;
            }
        }
        if !screen.waiting
            && let Some(notice) = self.notice.take()
        {
            screen.hint = notice;
            dirty = true;
        }
        Ok(dirty)
    }

    /// Ends the project dialog and asks for the next view at once, so that the
    /// one underneath, which may have expired, does not appear.
    fn leave_desk(&mut self, project: Option<ProjectId>) -> Result<(), String> {
        // Its connection ends before the driver may need another one.
        self.running = self.desk.take().and_then(projects::Desk::close);
        let action = match project {
            Some(project) => projects::Action::Enter { project },
            None => projects::Action::Open,
        };
        let command = Command::Domain(Domain::Projects(action));
        self.screen.request(command, &self.sender)?;
        if !self.screen.waiting {
            self.tick()?;
        }
        Ok(())
    }

    /// Applies one input. Returns whether the pane has to be drawn again.
    ///
    /// # Errors
    /// Returns display text once the driver is gone.
    pub(crate) fn handle_event(&mut self, event: PaneEvent) -> Result<bool, String> {
        if let Some(visit) = &mut self.visit {
            return match visit.handle_event(event) {
                super::local::Step::Idle => Ok(false),
                super::local::Step::Redraw => Ok(true),
                super::local::Step::Leave => {
                    self.visit = None;
                    // A hosted view that expired meanwhile must not appear.
                    self.tick()?;
                    Ok(true)
                }
            };
        }
        if let Some(desk) = &mut self.desk {
            return match desk.event(event) {
                projects::Step::Idle => Ok(false),
                projects::Step::Redraw => Ok(true),
                projects::Step::Leave(project) => {
                    self.leave_desk(project)?;
                    Ok(true)
                }
            };
        }
        if let Some(local) = &self.local
            && matches!(&event, PaneEvent::Key(key)
                if key.kind == KeyEventKind::Press
                    && key.modifiers == KeyModifiers::ALT
                    && key.code == KeyCode::Char('l'))
        {
            let free = self.usable
                && self.screen.editor.is_none()
                && self.screen.confirmation.is_none()
                && self.screen.picker.is_none();
            if free {
                self.visit = Some(super::local::LocalPane::open(Arc::clone(local), None));
            }
            return Ok(free);
        }
        let screen = &mut self.screen;
        match event {
            PaneEvent::Key(_) if !self.usable => return Ok(false),
            PaneEvent::Key(key) => match screen.key(key) {
                Some(
                    command @ Command::Domain(Domain::Live(
                        LiveAction::Stop { .. } | LiveAction::Withdraw,
                    )),
                ) => screen.control(command, &self.sender)?,
                Some(command) => screen.request(command, &self.sender)?,
                None => {}
            },
            PaneEvent::Paste(value) => {
                let value = Zeroizing::new(value);
                if screen.waiting {
                    return Ok(false);
                }
                screen.insert(&value);
            }
            PaneEvent::Wheel { up: true } => screen.scroll = screen.scroll.saturating_sub(3),
            PaneEvent::Wheel { up: false } => {
                screen.scroll = screen.scroll.saturating_add(3).min(screen.maximum);
            }
        }
        Ok(true)
    }

    /// Draws into `area`. `embedded` selects the texts for the chat TUI.
    pub(crate) fn render(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect, embedded: bool) {
        self.usable = usable(area.width, area.height);
        if let Some(visit) = &mut self.visit {
            visit.render(frame, area);
            return;
        }
        if let Some(desk) = &mut self.desk {
            desk.render(frame, area);
            return;
        }
        render::draw_in(frame, area, &mut self.screen, embedded);
    }

    /// Confirmed assistant name, if any, and the kind of the current view.
    pub(crate) fn header(&self) -> (Option<&str>, PaneMode) {
        if self.visit.is_some() {
            return (None, PaneMode::Local);
        }
        let name = self.screen.assistant.as_deref();
        if self.desk.is_some() {
            return (name, PaneMode::View);
        }
        let view = &self.screen.view;
        let mode = if self.screen.waiting {
            PaneMode::Waiting
        } else if name.is_none() && !view.options.is_empty() {
            PaneMode::Choose
        } else if name.is_none() {
            PaneMode::Closed
        } else if view.submit_review.is_some() || self.screen.sending() {
            PaneMode::Conversation
        } else if view.latest {
            PaneMode::ReadOnly
        } else {
            PaneMode::View
        };
        (name, mode)
    }
}

impl Drop for PersonalPane {
    fn drop(&mut self) {
        wipe(&mut self.screen.view);
        self.screen.assistant.zeroize();
        self.screen.hint.zeroize();
        if let Some((prompt, _)) = &mut self.screen.confirmation {
            prompt.zeroize();
        }
        if let Some(ActivityUpdate::Status { line, .. }) = &mut self.screen.activity {
            line.zeroize();
        }
        // A reply that arrived after the last tick was never shown.
        self.replies.close();
        while let Ok(reply) = self.replies.try_recv() {
            if let Ok(mut view) = reply {
                wipe(&mut view);
            }
        }
    }
}

#[cfg(test)]
mod pane_tests {
    use super::*;
    use crate::project_memory_view::{Answer, NotDone, ProjectSource, ReadFault, SourceFuture};
    use crate::test_support::{TestError, TestResult, ctx, display_buffer_text};
    use harw_protocol::project_memory::{
        PartId, ProjectCreateParams, ProjectCreateResult, ProjectMemoryChange,
        ProjectMemoryDeleteParams, ProjectMemoryRelinkParams, ProjectMemorySourcesResult,
        ProjectMemoryState, ProjectMemoryUpdateParams, ProjectMemoryView,
    };
    use harw_protocol::session_wire::ProjectsResult;
    use harw_protocol::uia::AssistantInstanceId;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::mpsc;

    type Driver = (Receiver<Command>, Sender<Result<View, String>>);

    fn opened() -> TestResult<(PersonalPane, Driver)> {
        let (sender, commands) = mpsc::channel(1);
        let (views, replies) = mpsc::channel(1);
        let pane = PersonalPane::open(sender, replies, None)
            .map_err(|_| TestError::Missing("open pane"))?;
        Ok((pane, (commands, views)))
    }

    fn chat(status: &str) -> View {
        View {
            title: "Mara · Conversation".into(),
            assistant: Some("Mara\nSpoofed".into()),
            rows: vec!["Hello".into()],
            status: status.into(),
            submit_review: Some("page".into()),
            latest: true,
            ..View::default()
        }
    }

    fn drawn(pane: &mut PersonalPane, area: Rect) -> TestResult<String> {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30))
            .map_err(ctx("test terminal"))?;
        terminal
            .draw(|frame| pane.render(frame, area, true))
            .map_err(ctx("draw"))?;
        Ok(display_buffer_text(terminal.backend().buffer()))
    }

    fn press(code: KeyCode) -> PaneEvent {
        PaneEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn the_header_keeps_the_name_until_the_assistant_may_change() -> TestResult {
        let (mut pane, (mut commands, views)) = opened()?;
        assert_eq!(pane.header(), (None, PaneMode::Waiting));
        assert!(matches!(commands.try_recv(), Ok(Command::Open)));
        views
            .try_send(Ok(chat("")))
            .map_err(|_| TestError::Missing("first view"))?;
        assert_eq!(pane.tick(), Ok(true));
        assert_eq!(
            pane.header(),
            (Some("Mara Spoofed"), PaneMode::Conversation)
        );
        // An area too small to review anything accepts no key.
        assert_eq!(pane.handle_event(press(KeyCode::F(3))), Ok(false));
        drawn(&mut pane, Rect::new(40, 0, 60, 30))?;
        assert_eq!(pane.handle_event(press(KeyCode::F(3))), Ok(true));
        assert_eq!(pane.header(), (Some("Mara Spoofed"), PaneMode::Waiting));
        assert!(matches!(commands.try_recv(), Ok(Command::Settings)));
        views
            .try_send(Ok(chat("")))
            .map_err(|_| TestError::Missing("second view"))?;
        assert_eq!(pane.tick(), Ok(true));
        assert_eq!(pane.handle_event(press(KeyCode::F(2))), Ok(true));
        assert_eq!(pane.header(), (None, PaneMode::Waiting));
        assert!(pane.screen.view.rows.is_empty());
        drop(views);
        assert!(pane.tick().is_err());
        Ok(())
    }

    #[test]
    fn the_embedded_view_stays_in_its_area_and_names_the_followed_job() -> TestResult {
        let (mut pane, (_commands, views)) = opened()?;
        let area = Rect::new(4, 0, 96, 30);
        let (job, updates) = tokio::sync::watch::channel(ActivityUpdate::Checking);
        views
            .try_send(Ok(View {
                activity: Some(updates),
                ..chat("Pending delivery")
            }))
            .map_err(|_| TestError::Missing("view with job"))?;
        assert_eq!(pane.tick(), Ok(true));
        let text = drawn(&mut pane, area)?;
        assert!(text.contains("Checking job status"), "{text}");
        assert!(text.contains("Pending delivery"), "{text}");
        assert!(text.contains("Ctrl+Q Close pane"), "{text}");
        assert!(text.lines().all(|line| line.starts_with("    ")), "{text}");
        // An expired status is reported as unavailable, not repeated.
        job.send(ActivityUpdate::Status {
            line: "Stale-Job".into(),
            valid_until: Instant::now(),
        })
        .map_err(|_| TestError::Missing("job stream"))?;
        assert_eq!(pane.tick(), Ok(true));
        let text = drawn(&mut pane, area)?;
        assert!(text.contains("Job status unavailable"), "{text}");
        assert!(!text.contains("Stale-Job"), "{text}");
        Ok(())
    }

    #[test]
    fn an_embedded_error_never_offers_to_quit_the_program() -> TestResult {
        let (mut pane, (_commands, views)) = opened()?;
        views
            .try_send(Err("Access lost".into()))
            .map_err(|_| TestError::Missing("error view"))?;
        assert_eq!(pane.tick(), Ok(true));
        // A high pane repeats the short list, a low one has it as its footer.
        for (height, lists) in [(30, 2), (14, 1)] {
            let text = drawn(&mut pane, Rect::new(0, 0, 100, height))?;
            assert!(text.contains("Access lost"), "{text}");
            assert!(!text.contains("Ctrl+Q Quit"), "{text}");
            assert_eq!(text.matches("F1 Inbox").count(), lists, "{text}");
        }
        Ok(())
    }

    fn live(update: LiveUpdate, sending: bool) -> (tokio::sync::watch::Sender<LiveUpdate>, View) {
        let (sender, updates) = tokio::sync::watch::channel(update);
        let view = View {
            live: Some(LiveView { updates, sending }),
            submit_review: (!sending).then(|| "page".into()),
            latest: !sending,
            ..chat("")
        };
        (sender, view)
    }

    fn writing(text: &str) -> LiveUpdate {
        LiveUpdate {
            phase: LivePhase::Writing,
            own: true,
            turn: Some(std::num::NonZeroU64::MIN),
            text: std::sync::Arc::new(Zeroizing::new(text.into())),
            can_stop: true,
            ..LiveUpdate::default()
        }
    }

    fn ctrl_x() -> PaneEvent {
        PaneEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL))
    }

    #[test]
    fn a_stop_is_sent_once_and_keeps_the_view_and_the_draft() -> TestResult {
        let (mut pane, (mut commands, views)) = opened()?;
        assert!(matches!(commands.try_recv(), Ok(Command::Open)));
        let area = Rect::new(0, 0, 100, 30);
        let (_updates, view) = live(writing("Half\x1b[2J a reply"), true);
        views
            .try_send(Ok(view))
            .map_err(|_| TestError::Missing("sending view"))?;
        assert_eq!(pane.tick(), Ok(true));
        let text = drawn(&mut pane, area)?;
        assert!(
            text.contains(" a reply") && text.contains("not saved yet"),
            "{text}"
        );
        assert!(
            text.contains("Running jobs continue") && !text.contains('\x1b'),
            "{text}"
        );
        // The composer collects the next draft, Enter sends nothing.
        assert_eq!(pane.handle_event(PaneEvent::Paste("next".into())), Ok(true));
        assert_eq!(pane.handle_event(press(KeyCode::Enter)), Ok(true));
        assert_eq!(pane.handle_event(press(KeyCode::F(2))), Ok(true));
        assert!(commands.try_recv().is_err());
        for _ in 0..2 {
            assert_eq!(pane.handle_event(ctrl_x()), Ok(true));
        }
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Domain(Domain::Live(LiveAction::Stop { turn })))
                if turn == std::num::NonZeroU64::MIN
        ));
        assert!(commands.try_recv().is_err());
        assert_eq!(pane.header().1, PaneMode::Conversation);
        assert!(drawn(&mut pane, area)?.contains(" a reply"));
        // The final view of the same assistant keeps the draft.
        views
            .try_send(Ok(chat("Sent")))
            .map_err(|_| TestError::Missing("final view"))?;
        assert_eq!(pane.tick(), Ok(true));
        assert_eq!(pane.screen.draft.as_str(), "next");
        assert!(!drawn(&mut pane, area)?.contains(" a reply"));
        Ok(())
    }

    #[test]
    fn a_draft_of_a_send_never_reaches_another_assistant() -> TestResult {
        for next in [
            Ok(View {
                assistant: Some("Someone else".into()),
                ..chat("")
            }),
            Err("Access lost".to_owned()),
        ] {
            let (mut pane, (_commands, views)) = opened()?;
            let (_updates, view) = live(LiveUpdate::default(), true);
            views
                .try_send(Ok(view))
                .map_err(|_| TestError::Missing("sending view"))?;
            assert_eq!(pane.tick(), Ok(true));
            drawn(&mut pane, Rect::new(0, 0, 100, 30))?;
            assert_eq!(pane.handle_event(PaneEvent::Paste("next".into())), Ok(true));
            assert_eq!(pane.screen.draft.as_str(), "next");
            views
                .try_send(next)
                .map_err(|_| TestError::Missing("final view"))?;
            assert_eq!(pane.tick(), Ok(true));
            assert!(pane.screen.draft.is_empty());
        }
        Ok(())
    }

    #[test]
    fn a_saved_reply_loads_the_history_unless_a_draft_is_open() -> TestResult {
        for draft in [true, false] {
            let (mut pane, (mut commands, views)) = opened()?;
            assert!(matches!(commands.try_recv(), Ok(Command::Open)));
            let (updates, view) = live(writing("text"), false);
            views
                .try_send(Ok(view))
                .map_err(|_| TestError::Missing("view"))?;
            assert_eq!(pane.tick(), Ok(true));
            drawn(&mut pane, Rect::new(0, 0, 100, 30))?;
            if draft {
                pane.handle_event(PaneEvent::Paste("draft".into()))
                    .map_err(|_| TestError::Missing("draft"))?;
            }
            updates.send_replace(LiveUpdate {
                phase: LivePhase::Saved,
                can_stop: false,
                ..writing("text")
            });
            assert_eq!(pane.tick(), Ok(true));
            assert_eq!(matches!(commands.try_recv(), Ok(Command::Latest)), !draft);
            assert_eq!(pane.screen.draft.is_empty(), !draft);
        }
        Ok(())
    }

    #[test]
    fn a_revoked_live_view_removes_its_text() -> TestResult {
        let (mut pane, (_commands, views)) = opened()?;
        let (updates, view) = live(writing("private words"), false);
        views
            .try_send(Ok(view))
            .map_err(|_| TestError::Missing("view"))?;
        assert_eq!(pane.tick(), Ok(true));
        let area = Rect::new(0, 0, 100, 30);
        assert!(drawn(&mut pane, area)?.contains("private words"));
        pane.screen.insert("parked draft");
        pane.screen.rest_draft();
        assert!(!pane.screen.resting.is_empty());
        updates.send_replace(LiveUpdate {
            phase: LivePhase::Revoked,
            ..LiveUpdate::default()
        });
        assert_eq!(pane.tick(), Ok(true));
        assert!(pane.screen.live.is_none() && pane.screen.view.rows.is_empty());
        assert!(pane.screen.resting.is_empty() && pane.screen.chosen_for.is_none());
        assert!(pane.screen.view.submit_review.is_none() && updates.is_closed());
        assert!(!pane.screen.view.subtitle.is_empty());
        assert!(!drawn(&mut pane, area)?.contains("private words"));
        pane.screen.show(Ok(chat("")));
        assert!(pane.screen.draft.is_empty());
        Ok(())
    }

    fn fact(name: &str) -> FactPick {
        FactPick {
            row: AssistantMemoryRow {
                space: "house".into(),
                fact: name.into(),
                project: false,
                revision: 3,
                updated: jiff::Timestamp::UNIX_EPOCH,
                can_save: true,
                read_revision: 5,
                inference_revision: Some(6),
                outreach_revision: None,
                inference: true,
                outreach: false,
            },
            context: "context".into(),
            sharing: std::num::NonZeroU64::MIN,
            until: Instant::now() + Duration::from_secs(600),
        }
    }

    fn memories(picks: Vec<FactPick>) -> View {
        View {
            options: picks
                .into_iter()
                .map(|pick| OptionRow {
                    label: "Use".into(),
                    command: Command::PickFact(pick),
                    confirmation: None,
                })
                .collect(),
            submit_review: None,
            latest: false,
            ..chat("")
        }
    }

    fn tap(screen: &mut Screen, code: KeyCode, modifiers: KeyModifiers) -> Option<Command> {
        screen.key(KeyEvent::new(code, modifiers))
    }

    fn enter(screen: &mut Screen) -> Option<Command> {
        tap(screen, KeyCode::Enter, KeyModifiers::NONE)
    }

    fn names(screen: &Screen) -> Vec<&str> {
        let rows = screen.facts.iter();
        rows.map(|pick| pick.row.fact.as_str()).collect()
    }

    /// The newest page after these facts were picked in the memory view.
    fn composing(picks: Vec<FactPick>) -> Screen {
        let mut screen = Screen::default();
        screen.show(Ok(chat("")));
        for pick in picks {
            screen.pick(pick);
        }
        screen.show(Ok(chat("")));
        screen
    }

    fn changed(name: &str, change: impl FnOnce(&mut FactPick)) -> FactPick {
        let mut pick = fact(name);
        change(&mut pick);
        pick
    }

    #[test]
    fn a_picked_fact_stays_until_the_assistant_changes() -> Result<(), String> {
        let (sender, mut commands) = mpsc::channel(1);
        let mut screen = Screen::default();
        screen.show(Ok(memories(vec![fact("food")])));
        // Picking stays in the view and sends nothing.
        assert!(enter(&mut screen).is_none());
        assert_eq!(names(&screen), ["food"]);
        assert!(screen.view.options.len() == 1 && !screen.waiting);
        screen.request(Command::Latest, &sender)?;
        assert!(matches!(commands.try_recv(), Ok(Command::Latest)));
        assert!(screen.fact_lines().is_empty());
        screen.show(Ok(chat("")));
        let lines = screen.fact_lines();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[2], "[1] house / food · v3");
        screen.request(Command::Directory, &sender)?;
        assert!(screen.facts.is_empty());
        for next in [
            Ok(View {
                assistant: Some("Someone else".into()),
                ..chat("")
            }),
            Ok(View {
                assistant: None,
                ..chat("")
            }),
            Err("Access lost".to_owned()),
        ] {
            let mut screen = composing(vec![fact("food")]);
            assert_eq!(names(&screen), ["food"]);
            screen.show(next);
            assert!(screen.facts.is_empty());
        }
        Ok(())
    }

    #[test]
    fn only_the_owner_adds_removes_or_replaces_a_fact() {
        let mut screen = composing(vec![fact("food"), fact("tools")]);
        // The same row again removes it, a newer version replaces it.
        screen.pick(fact("food"));
        assert_eq!(names(&screen), ["tools"]);
        screen.pick(changed("tools", |pick| pick.row.revision = 4));
        assert_eq!(names(&screen), ["tools"]);
        assert_eq!(screen.facts[0].row.revision, 4);
        for refused in [
            changed("project", |pick| pick.row.project = true),
            changed("private", |pick| pick.row.inference = false),
            changed("late", |pick| pick.until = Instant::now()),
        ] {
            screen.hint.clear();
            screen.pick(refused);
            assert_eq!(names(&screen), ["tools"]);
            assert!(!screen.hint.is_empty());
        }
        // Facts of an earlier approval leave together.
        screen.pick(changed("food", |pick| pick.context = "newer".into()));
        assert_eq!(names(&screen), ["food"]);
        for index in 0..9 {
            screen.pick(changed(&format!("fact-{index}"), |pick| {
                pick.context = "newer".into();
            }));
        }
        assert_eq!(screen.facts.len(), MAX_FACTS);
        assert!(screen.hint.contains('8'));
        assert!(tap(&mut screen, KeyCode::Char('1'), KeyModifiers::ALT).is_none());
        assert_eq!(names(&screen)[0], "fact-0");
        assert!(tap(&mut screen, KeyCode::Char('8'), KeyModifiers::ALT).is_none());
        assert_eq!(screen.facts.len(), 7);
        // Without Alt the digit is text.
        assert!(tap(&mut screen, KeyCode::Char('1'), KeyModifiers::NONE).is_none());
        assert_eq!((screen.facts.len(), screen.draft.as_str()), (7, "1"));
    }

    #[test]
    fn an_expired_fact_removes_the_whole_selection() -> TestResult {
        let (mut pane, (_commands, views)) = opened()?;
        views
            .try_send(Ok(chat("")))
            .map_err(|_| TestError::Missing("view"))?;
        assert_eq!(pane.tick(), Ok(true));
        pane.screen.pick(fact("food"));
        pane.screen.pick(fact("tools"));
        assert_eq!(pane.tick(), Ok(false));
        pane.screen.insert("Question");
        pane.screen.facts[1].until = Instant::now();
        assert_eq!(pane.tick(), Ok(true));
        assert!(pane.screen.facts.is_empty() && !pane.screen.hint.is_empty());
        assert_eq!(pane.screen.draft.as_str(), "Question");
        Ok(())
    }

    #[test]
    fn a_message_with_facts_is_sent_once_with_the_shown_rows() -> Result<(), String> {
        let (sender, mut commands) = mpsc::channel(1);
        for refused in [true, false] {
            let mut screen = composing(vec![fact("food"), fact("tools")]);
            screen.insert("Question");
            let command = enter(&mut screen).ok_or("no message")?;
            assert!(enter(&mut screen).is_none());
            screen.request(command, &sender)?;
            assert!(screen.facts.is_empty() && screen.draft.is_empty());
            let (text, facts) = match commands.try_recv() {
                Ok(Command::SubmitWithFacts {
                    text,
                    facts,
                    review,
                }) if review == "page" => (text, facts),
                _ => return Err("other command".into()),
            };
            assert_eq!(text.as_str(), "Question");
            assert_eq!(facts.len(), 2);
            assert!(facts[0].row == fact("food").row && facts[1].row == fact("tools").row);
            assert!(commands.try_recv().is_err());
            // A refusal first shows the memory view without a composer.
            screen.show(Ok(View {
                recall_refused: refused,
                ..memories(Vec::new())
            }));
            assert!(screen.draft.is_empty());
            screen.request(Command::Latest, &sender)?;
            assert!(matches!(commands.try_recv(), Ok(Command::Latest)));
            screen.show(Ok(chat("")));
            assert_eq!(screen.draft.as_str(), if refused { "Question" } else { "" });
            assert_eq!(screen.cursor, screen.draft.len());
            assert_eq!(screen.hint.is_empty(), !refused);
            assert!(screen.facts.is_empty());
        }
        Ok(())
    }

    #[test]
    fn unsent_text_outlives_a_view_that_only_ran_out() -> TestResult {
        for (current, next, kept) in [
            (true, "Mara", "Question"),
            (true, "Someone else", ""),
            (false, "Mara", ""),
        ] {
            let (mut pane, (mut commands, views)) = opened()?;
            assert!(matches!(commands.try_recv(), Ok(Command::Open)));
            let named = |view: View| View {
                assistant: Some("Mara".into()),
                ..view
            };
            pane.screen.show(Ok(named(chat(""))));
            pane.screen.pick(fact("food"));
            pane.screen.insert("Question");
            let command = enter(&mut pane.screen).ok_or(TestError::Missing("message"))?;
            pane.screen
                .request(command, &pane.sender)
                .map_err(|_| TestError::Missing("send"))?;
            assert!(matches!(
                commands.try_recv(),
                Ok(Command::SubmitWithFacts { .. })
            ));
            views
                .try_send(Ok(View {
                    recall_refused: true,
                    valid_until: Some(Instant::now()),
                    current_visit: Some(Box::new(move || current)),
                    ..named(memories(Vec::new()))
                }))
                .map_err(|_| TestError::Missing("refused view"))?;
            assert_eq!(pane.tick(), Ok(true));
            assert!(pane.screen.failed && pane.screen.draft.is_empty());
            pane.screen
                .request(Command::Latest, &pane.sender)
                .map_err(|_| TestError::Missing("reload"))?;
            assert!(matches!(commands.try_recv(), Ok(Command::Latest)));
            views
                .try_send(Ok(View {
                    assistant: Some(next.into()),
                    ..chat("")
                }))
                .map_err(|_| TestError::Missing("next view"))?;
            assert_eq!(pane.tick(), Ok(true));
            assert_eq!(pane.screen.draft.as_str(), kept);
        }
        Ok(())
    }

    #[test]
    fn a_full_channel_gives_back_the_text_and_keeps_the_facts() -> Result<(), String> {
        let (sender, mut commands) = mpsc::channel(1);
        sender
            .try_send(Command::Latest)
            .map_err(|_| "fill channel")?;
        let mut screen = composing(vec![fact("food")]);
        screen.insert("Question");
        let command = enter(&mut screen).ok_or("no message")?;
        screen.request(command, &sender)?;
        assert_eq!(screen.draft.as_str(), "Question");
        assert_eq!(names(&screen), ["food"]);
        assert!(!screen.waiting && !screen.asked && screen.parked.text.is_empty());
        assert!(matches!(commands.try_recv(), Ok(Command::Latest)));
        assert!(commands.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn a_command_or_a_long_text_keeps_the_draft_and_sends_nothing() {
        let mut screen = composing(vec![fact("food")]);
        screen.insert(" /persona Question");
        assert!(enter(&mut screen).is_none());
        assert_eq!(screen.draft.as_str(), " /persona Question");
        assert_eq!(names(&screen), ["food"]);
        assert!(!screen.hint.is_empty());
        let limit = MAX_ASSISTANT_SUBMIT_TEXT_BYTES - "/recall-spaces house:food ".len();
        let mut screen = composing(vec![fact("food")]);
        screen.insert(&"a".repeat(limit + 1));
        assert!(screen.draft.is_empty() && screen.hint.contains(&limit.to_string()));
        screen.insert(&"a".repeat(limit));
        assert!(matches!(
            enter(&mut screen),
            Some(Command::SubmitWithFacts { text, .. }) if text.len() == limit
        ));
        // A fact added afterwards can make the text too long.
        let mut screen = composing(Vec::new());
        screen.insert(&"a".repeat(limit + 1));
        screen.pick(fact("food"));
        assert!(enter(&mut screen).is_none());
        assert_eq!(screen.draft.len(), limit + 1);
        assert!(tap(&mut screen, KeyCode::Char('1'), KeyModifiers::ALT).is_none());
        assert!(matches!(
            enter(&mut screen),
            Some(Command::Submit { text, review }) if text.len() == limit + 1 && review == "page"
        ));
    }

    #[test]
    fn a_prepared_message_is_confirmed_together_with_its_facts() -> Result<(), String> {
        let (sender, _commands) = mpsc::channel(1);
        let mut screen = composing(vec![fact("food")]);
        screen.insert("Question with a file");
        screen.document = true;
        assert!(enter(&mut screen).is_none());
        let prompt = screen.confirmation.as_ref().map(|(prompt, _)| prompt);
        assert!(prompt.is_some_and(|prompt| {
            prompt.contains("Question with a file") && prompt.contains("house / food · v3")
        }));
        (screen.reviewed_end, screen.maximum) = (true, 0);
        let command = tap(&mut screen, KeyCode::Char('y'), KeyModifiers::NONE);
        let command = command.ok_or("no message")?;
        assert!(matches!(
            &command,
            Command::SubmitWithFacts { text, facts, review }
                if text.as_str() == "Question with a file" && facts.len() == 1 && review == "page"
        ));
        // A refused document needs its review again.
        screen.request(command, &sender)?;
        screen.show(Ok(View {
            recall_refused: true,
            ..chat("")
        }));
        assert_eq!(screen.draft.as_str(), "Question with a file");
        assert!(enter(&mut screen).is_none() && screen.confirmation.is_some());
        // The text of a prepared answer is refused as a whole.
        let mut screen = composing(vec![fact("food")]);
        screen.confirm(
            "/persona Question".into(),
            Command::Submit {
                text: Zeroizing::new("/persona Question".into()),
                review: "page".into(),
            },
        );
        assert!(screen.confirmation.is_none() && !screen.hint.is_empty());
        Ok(())
    }

    fn alt(screen: &mut Screen, key: char) {
        assert!(tap(screen, KeyCode::Char(key), KeyModifiers::ALT).is_none());
    }

    const DISCUSS: TurnChoice = TurnChoice {
        purpose: None,
        restriction: Some(AssistantTurnRestriction::DiscussOnly),
    };

    /// A page with a chosen restriction and a typed question.
    fn discussing(picks: Vec<FactPick>) -> Screen {
        let mut screen = composing(picks);
        alt(&mut screen, 'r');
        assert_eq!(screen.choice, DISCUSS);
        screen.insert("Question");
        screen
    }

    #[test]
    fn the_keys_reach_every_offered_choice_and_return_to_none() {
        let mut screen = composing(Vec::new());
        assert!(screen.fact_lines()[0].starts_with("Purpose: Automatic · Restriction: No"));
        for expected in PURPOSES.into_iter().skip(1).chain([None]) {
            alt(&mut screen, 'p');
            assert_eq!(screen.choice.purpose, expected);
        }
        for expected in RESTRICTIONS.into_iter().skip(1).chain([None]) {
            alt(&mut screen, 'r');
            assert_eq!(screen.choice.restriction, expected);
        }
        assert!(screen.draft.is_empty());
        // Without a composer the keys change nothing.
        screen.show(Ok(memories(Vec::new())));
        alt(&mut screen, 'r');
        assert!(screen.choice.is_default() && screen.fact_lines().is_empty());
    }

    #[test]
    fn a_choice_travels_with_every_message_until_it_is_reset() -> Result<(), String> {
        let (sender, mut commands) = mpsc::channel(1);
        for picks in [Vec::new(), vec![fact("food")]] {
            let count = picks.len();
            let mut screen = discussing(picks);
            let command = enter(&mut screen).ok_or("no message")?;
            screen.request(command, &sender)?;
            assert!(screen.waiting && screen.choice == DISCUSS);
            assert!(matches!(
                commands.try_recv(),
                Ok(Command::SubmitChosen { text, facts, choice: DISCUSS, review })
                    if text.as_str() == "Question" && facts.len() == count && review == "page"
            ));
            // The text of a started send never returns, but the choice stays.
            screen.show(Err("Access lost".to_owned()));
            assert_eq!(screen.choice, DISCUSS);
            screen.show(Ok(chat("")));
            assert!(screen.draft.is_empty() && screen.choice == DISCUSS);
            for _ in 1..RESTRICTIONS.len() {
                alt(&mut screen, 'r');
            }
            screen.insert("Question");
            assert!(matches!(
                enter(&mut screen),
                Some(Command::Submit { text, .. }) if text.as_str() == "Question"
            ));
        }
        Ok(())
    }

    #[test]
    fn a_choice_never_reaches_another_assistant() -> Result<(), String> {
        let (sender, mut commands) = mpsc::channel(1);
        let mut screen = discussing(Vec::new());
        screen.show(Ok(View {
            assistant: Some("Someone else".into()),
            ..chat("")
        }));
        assert!(screen.choice.is_default());
        let mut screen = discussing(Vec::new());
        screen.request(Command::Directory, &sender)?;
        assert!(matches!(commands.try_recv(), Ok(Command::Directory)));
        assert!(screen.choice.is_default() && screen.chosen_for.is_none());
        screen.show(Ok(chat("")));
        assert!(screen.choice.is_default());
        Ok(())
    }

    #[test]
    fn a_refused_choice_returns_the_draft_with_its_restriction() -> Result<(), String> {
        let (sender, mut commands) = mpsc::channel(1);
        let mut screen = discussing(Vec::new());
        let command = enter(&mut screen).ok_or("no message")?;
        screen.request(command, &sender)?;
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::SubmitChosen { .. })
        ));
        // The refusal can first show a view without a composer.
        screen.show(Ok(View {
            choice_refused: true,
            ..memories(Vec::new())
        }));
        screen.request(Command::Latest, &sender)?;
        assert!(matches!(commands.try_recv(), Ok(Command::Latest)));
        screen.show(Ok(chat("")));
        assert_eq!(screen.draft.as_str(), "Question");
        assert_eq!(screen.choice, DISCUSS);
        assert_eq!(screen.hint, choice_refused());
        Ok(())
    }

    #[test]
    fn a_full_channel_keeps_the_text_and_the_choice() -> Result<(), String> {
        let (sender, _commands) = mpsc::channel(1);
        sender
            .try_send(Command::Latest)
            .map_err(|_| "fill channel")?;
        let mut screen = discussing(Vec::new());
        let command = enter(&mut screen).ok_or("no message")?;
        screen.request(command, &sender)?;
        assert_eq!(screen.draft.as_str(), "Question");
        assert!(!screen.waiting && screen.choice == DISCUSS);
        Ok(())
    }

    #[test]
    fn a_prepared_message_is_confirmed_together_with_its_choice() {
        let mut screen = discussing(Vec::new());
        screen.document = true;
        assert!(enter(&mut screen).is_none());
        assert!(matches!(
            &screen.confirmation,
            Some((prompt, Command::SubmitChosen { choice: DISCUSS, .. }))
                if prompt.ends_with(&DISCUSS.text())
        ));
        // Without facts no approval of a memory can end.
        assert!(!screen.expire_facts() && screen.confirmation.is_some());
        let mut screen = discussing(vec![fact("food")]);
        screen.document = true;
        assert!(enter(&mut screen).is_none() && screen.confirmation.is_some());
        screen.facts[0].until = Instant::now();
        assert!(screen.expire_facts() && screen.confirmation.is_none());
    }

    /// The newest page of one conversation. `None` is the main one.
    fn conversation(thread: Option<&str>) -> View {
        View {
            conversation: thread.map(str::to_owned),
            threads: true,
            ..chat("")
        }
    }

    /// The list of conversations, which has no composer.
    fn conversations(thread: Option<&str>) -> View {
        View {
            submit_review: None,
            latest: false,
            ..conversation(thread)
        }
    }

    #[test]
    fn unsent_parts_stay_with_their_conversation() -> Result<(), String> {
        let (sender, mut commands) = mpsc::channel(1);
        let mut screen = Screen::default();
        screen.show(Ok(conversation(None)));
        assert!(screen.fact_lines()[0].ends_with("Alt+T Conversations"));
        screen.pick(fact("food"));
        let file = attachments::prepare("plan.txt", Zeroizing::new(b"plan".to_vec()));
        screen.files.push(file.map_err(|_| "no file")?);
        alt(&mut screen, 'r');
        screen.insert("Main question");
        // No question about the draft, and it waits only after the request.
        let list = tap(&mut screen, KeyCode::Char('t'), KeyModifiers::ALT);
        let list = list.ok_or("no list")?;
        assert!(screen.confirmation.is_none());
        sender.try_send(Command::Open).map_err(|_| "full")?;
        screen.request(list.clone(), &sender)?;
        assert_eq!(screen.draft.as_str(), "Main question");
        assert!(matches!(commands.try_recv(), Ok(Command::Open)));
        screen.request(list, &sender)?;
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Domain(Domain::Threads(threads::Action::Open)))
        ));
        screen.show(Ok(conversations(None)));
        assert!(screen.draft.is_empty());
        assert_eq!((names(&screen).len(), screen.files.len()), (1, 1));
        screen.show(Ok(conversation(Some("house"))));
        assert!(screen.draft.is_empty() && screen.choice.is_default());
        assert!(screen.facts.is_empty() && screen.files.is_empty());
        screen.insert("House question");
        screen.request(
            Command::Domain(Domain::Threads(threads::Action::Open)),
            &sender,
        )?;
        // An error in between changes no conversation.
        screen.show(Err("Access lost".to_owned()));
        assert!(screen.draft.is_empty());
        screen.show(Ok(conversation(None)));
        assert_eq!(screen.draft.as_str(), "Main question");
        assert_eq!(screen.cursor, "Main question".len());
        assert_eq!((names(&screen), screen.files.len()), (vec!["food"], 1));
        assert_eq!(screen.choice, DISCUSS);
        screen.show(Ok(conversation(Some("house"))));
        assert_eq!(screen.draft.as_str(), "House question");
        assert!(screen.facts.is_empty() && screen.choice.is_default());
        Ok(())
    }

    #[test]
    fn a_draft_waits_in_its_conversation_while_a_project_is_open() -> Result<(), String> {
        let (sender, mut commands) = mpsc::channel(1);
        let project = format!("project-{}", "0b".repeat(32));
        let mut screen = Screen::default();
        screen.show(Ok(conversation(None)));
        screen.insert("Main question");
        screen.request(
            Command::Domain(Domain::Projects(projects::Action::Open)),
            &sender,
        )?;
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Domain(Domain::Projects(projects::Action::Open)))
        ));
        screen.show(Ok(conversations(None)));
        screen.show(Ok(conversation(Some(&project))));
        assert!(screen.draft.is_empty());
        screen.insert("Project question");
        screen.request(
            Command::Domain(Domain::Projects(projects::Action::Leave)),
            &sender,
        )?;
        screen.show(Ok(conversation(None)));
        assert_eq!(screen.draft.as_str(), "Main question");
        screen.show(Ok(conversation(Some(&project))));
        assert_eq!(screen.draft.as_str(), "Project question");
        Ok(())
    }

    /// Creates one project once it is released, and counts the requests.
    #[derive(Default)]
    struct Projects {
        calls: AtomicUsize,
        release: tokio::sync::Notify,
    }

    impl ProjectSource for Projects {
        fn projects(
            &self,
            _: Option<String>,
        ) -> SourceFuture<'_, Result<ProjectsResult, ReadFault>> {
            Box::pin(async { Err(ReadFault::Failed) })
        }
        fn view(&self, _: String) -> SourceFuture<'_, Result<ProjectMemoryView, ReadFault>> {
            Box::pin(async { Err(ReadFault::Missing) })
        }
        fn sources(
            &self,
            _: String,
        ) -> SourceFuture<'_, Result<ProjectMemorySourcesResult, ReadFault>> {
            Box::pin(async { Err(ReadFault::Failed) })
        }
        fn create(
            &self,
            params: ProjectCreateParams,
        ) -> SourceFuture<'_, Result<Answer<ProjectCreateResult>, NotDone>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                self.release.notified().await;
                Ok(Answer {
                    value: ProjectCreateResult::Created {
                        memory: Box::new(ProjectMemoryView {
                            project_key: "key-of-the-host".into(),
                            label: params.name,
                            instance_id: params.instance_id,
                            project_id: ProjectId::parse(&"0a".repeat(16)).ok(),
                            part_id: PartId::parse(&"0b".repeat(32)).ok(),
                            revision: 1,
                            state: ProjectMemoryState::Isolated,
                            settings: None,
                            selected: Vec::new(),
                            unknown_origin_entries: None,
                        }),
                        session_id: None,
                    },
                    receipt_open: false,
                })
            })
        }
        fn update(
            &self,
            _: ProjectMemoryUpdateParams,
        ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
            Box::pin(async { Err(NotDone::Denied) })
        }
        fn relink(
            &self,
            _: ProjectMemoryRelinkParams,
        ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
            Box::pin(async { Err(NotDone::Denied) })
        }
        fn delete(
            &self,
            _: ProjectMemoryDeleteParams,
        ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
            Box::pin(async { Err(NotDone::Denied) })
        }
    }

    const SCREEN: Rect = Rect::new(0, 0, 100, 30);

    /// The list of projects that opens the dialog for a new one.
    fn managing(source: &Arc<Projects>) -> TestResult<View> {
        Ok(View {
            projects: Some(projects::Manager {
                source: source.clone(),
                assistant: AssistantInstanceId::parse("garden").map_err(ctx("assistant"))?,
                start: projects::Start::New,
            }),
            ..conversations(None)
        })
    }

    fn deliver(pane: &mut PersonalPane, driver: &Driver, view: View) -> TestResult {
        driver
            .1
            .try_send(Ok(view))
            .map_err(|_| TestError::Missing("view"))?;
        assert_eq!(pane.tick(), Ok(true));
        Ok(())
    }

    /// One key long after the dialog was drawn.
    fn act(pane: &mut PersonalPane, code: KeyCode) -> TestResult<projects::Step> {
        drawn(pane, SCREEN)?;
        let desk = pane.desk.as_mut().ok_or(TestError::Missing("dialog"))?;
        Ok(desk.event_at(press(code), Instant::now() + Duration::from_secs(60)))
    }

    /// Names an isolated project and sends it.
    fn send_new(pane: &mut PersonalPane) -> TestResult {
        let (down, enter) = (KeyCode::Down, KeyCode::Enter);
        for letter in "Garden".chars() {
            act(pane, KeyCode::Char(letter))?;
        }
        // Isolated, then past its three switches to the preview, then send.
        for code in [down, enter, down, down, down, down, enter, down, enter] {
            assert!(matches!(act(pane, code)?, projects::Step::Redraw));
        }
        assert!(pane.desk.as_ref().is_some_and(projects::Desk::busy));
        Ok(())
    }

    /// Ticks until the screen shows `text`.
    async fn until(pane: &mut PersonalPane, text: &str) -> TestResult {
        for _ in 0..200 {
            pane.tick().map_err(TestError::Unexpected)?;
            if drawn(pane, SCREEN)?.contains(text) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Err(TestError::Unexpected(format!("never shown: {text}")))
    }

    #[tokio::test]
    async fn the_project_dialog_takes_the_keys_and_returns_to_the_list() -> TestResult {
        let source = Arc::new(Projects::default());
        let (mut pane, mut driver) = opened()?;
        assert!(matches!(driver.0.try_recv(), Ok(Command::Open)));
        deliver(&mut pane, &driver, managing(&source)?)?;
        assert_eq!(pane.header(), (Some("Mara Spoofed"), PaneMode::View));
        assert!(drawn(&mut pane, SCREEN)?.contains("New project"));
        // A key right after the first frame changes nothing, here or below.
        assert_eq!(pane.handle_event(press(KeyCode::Char('x'))), Ok(false));
        assert!(pane.screen.draft.is_empty());
        assert!(matches!(
            act(&mut pane, KeyCode::Char('x'))?,
            projects::Step::Redraw
        ));
        // Without room for the text the dialog can only be left.
        drawn(&mut pane, Rect::new(0, 0, 30, 10))?;
        assert_eq!(pane.handle_event(press(KeyCode::Esc)), Ok(true));
        assert!(pane.desk.is_none() && pane.running.is_none());
        assert_eq!(Arc::strong_count(&source), 1);
        assert_eq!(pane.header().1, PaneMode::Waiting);
        assert!(matches!(
            driver.0.try_recv(),
            Ok(Command::Domain(Domain::Projects(projects::Action::Open)))
        ));
        assert!(driver.0.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn the_new_project_opens_its_conversation() -> TestResult {
        let source = Arc::new(Projects::default());
        let (mut pane, mut driver) = opened()?;
        assert!(matches!(driver.0.try_recv(), Ok(Command::Open)));
        deliver(&mut pane, &driver, managing(&source)?)?;
        send_new(&mut pane)?;
        source.release.notify_one();
        until(&mut pane, "The project was created").await?;
        let projects::Step::Leave(project) = act(&mut pane, KeyCode::Enter)? else {
            return Err(TestError::Missing("conversation"));
        };
        assert!(project.is_some());
        pane.leave_desk(project).map_err(TestError::Unexpected)?;
        assert!(matches!(
            driver.0.try_recv(),
            Ok(Command::Domain(Domain::Projects(projects::Action::Enter { project })))
                if project.as_str() == "0a".repeat(16)
        ));
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
        assert_eq!(Arc::strong_count(&source), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_change_that_outlives_its_dialog_is_told_once() -> TestResult {
        let source = Arc::new(Projects::default());
        let (mut pane, mut driver) = opened()?;
        assert!(matches!(driver.0.try_recv(), Ok(Command::Open)));
        deliver(&mut pane, &driver, managing(&source)?)?;
        send_new(&mut pane)?;
        let projects::Step::Leave(None) = act(&mut pane, KeyCode::Esc)? else {
            return Err(TestError::Missing("way out"));
        };
        pane.leave_desk(None).map_err(TestError::Unexpected)?;
        assert!(pane.running.is_some());
        assert!(matches!(
            driver.0.try_recv(),
            Ok(Command::Domain(Domain::Projects(projects::Action::Open)))
        ));
        // Meanwhile no second dialog opens.
        let second = Arc::new(Projects::default());
        deliver(&mut pane, &driver, managing(&second)?)?;
        assert!(pane.desk.is_none());
        assert!(pane.screen.hint.contains("still running"));
        assert_eq!(Arc::strong_count(&second), 1);

        source.release.notify_one();
        until(&mut pane, "The project was created").await?;
        assert!(pane.running.is_none() && !pane.screen.hint.contains("Garden"));
        pane.screen.hint.clear();
        pane.tick().map_err(TestError::Unexpected)?;
        assert!(pane.screen.hint.is_empty());
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
        deliver(&mut pane, &driver, managing(&second)?)?;
        assert!(pane.desk.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn without_the_driver_only_the_end_of_a_change_stays() -> TestResult {
        for sent in [false, true] {
            let source = Arc::new(Projects::default());
            let (mut pane, driver) = opened()?;
            deliver(&mut pane, &driver, managing(&source)?)?;
            if sent {
                send_new(&mut pane)?;
            }
            drop(driver);
            assert_eq!(pane.tick().is_err(), !sent);
            if sent {
                source.release.notify_one();
                until(&mut pane, "The project was created").await?;
                assert!(pane.leave_desk(None).is_err());
            }
            assert!(pane.desk.is_none());
        }
        Ok(())
    }

    #[test]
    fn a_resting_draft_never_reaches_another_assistant() -> Result<(), String> {
        let (sender, _commands) = mpsc::channel(4);
        for leaves in [true, false] {
            let mut screen = Screen::default();
            screen.show(Ok(conversation(Some("house"))));
            screen.insert("Question");
            screen.request(
                Command::Domain(Domain::Threads(threads::Action::Open)),
                &sender,
            )?;
            screen.show(Ok(conversations(Some("house"))));
            if leaves {
                screen.request(Command::Directory, &sender)?;
                assert!(screen.resting.is_empty() && screen.conversation.is_none());
            }
            screen.show(Ok(View {
                assistant: Some("Someone else".into()),
                ..conversation(Some("house"))
            }));
            assert!(screen.draft.is_empty() && screen.resting.is_empty());
        }
        Ok(())
    }

    #[test]
    fn a_setup_question_keeps_the_resting_text() -> Result<(), String> {
        for (text, expected) in [
            ("Why is it offline?", Some("/setup Why is it offline?")),
            ("/setup Why?", Some("/setup Why?")),
            ("/persona x", None),
        ] {
            let (sender, _commands) = mpsc::channel(2);
            let mut screen = Screen::default();
            screen.show(Ok(conversation(None)));
            screen.insert(text);
            screen.request(
                Command::Domain(Domain::Threads(threads::Action::Open)),
                &sender,
            )?;
            screen.show(Ok(View {
                options: vec![OptionRow {
                    label: "Setup question".into(),
                    command: Command::AskSetup,
                    confirmation: None,
                }],
                ..conversations(None)
            }));
            let asked = enter(&mut screen);
            assert_eq!(matches!(asked, Some(Command::Latest)), expected.is_some());
            assert_eq!(screen.hint.is_empty(), expected.is_some());
            screen.request(Command::Latest, &sender)?;
            screen.show(Ok(conversation(None)));
            assert_eq!(screen.draft.as_str(), expected.unwrap_or(text));
        }
        let mut screen = composing(Vec::new());
        screen.insert("/setup ");
        assert!(enter(&mut screen).is_none());
        assert_eq!(screen.draft.as_str(), "/setup ");
        Ok(())
    }

    #[test]
    fn a_refused_message_returns_only_to_its_conversation() -> Result<(), String> {
        let (sender, _commands) = mpsc::channel(1);
        let mut screen = Screen::default();
        screen.show(Ok(conversation(Some("house"))));
        alt(&mut screen, 'r');
        screen.insert("Question");
        let command = enter(&mut screen).ok_or("no message")?;
        screen.request(command, &sender)?;
        // The refusal first shows a view without a composer.
        screen.show(Ok(View {
            choice_refused: true,
            ..conversations(Some("house"))
        }));
        screen.show(Ok(conversation(None)));
        assert!(screen.draft.is_empty() && screen.choice.is_default());
        screen.show(Ok(conversation(Some("house"))));
        assert_eq!(screen.draft.as_str(), "Question");
        assert_eq!(screen.choice, DISCUSS);
        Ok(())
    }

    #[test]
    fn the_key_does_nothing_without_the_function() {
        let mut screen = composing(Vec::new());
        screen.insert("Question");
        alt(&mut screen, 't');
        assert_eq!(screen.draft.as_str(), "Question");
        assert!(screen.confirmation.is_none());
        assert!(!screen.fact_lines()[0].contains("Alt+T"));
    }

    #[test]
    fn the_applied_turn_names_only_what_the_host_reported() {
        let turn = |restriction| AssistantEffectiveTurn {
            purposes: vec![AssistantTurnPurpose::Explain, AssistantTurnPurpose::Recall],
            restriction,
        };
        let text = |restriction| applied_text(UiLanguage::English, &turn(restriction));
        assert_eq!(text(None), "Applied: Explain, Recall earlier things");
        assert_eq!(
            text(Some(AssistantTurnRestriction::DiscussOnly)),
            "Applied: Explain, Recall earlier things · Discuss only"
        );
    }

    #[test]
    fn a_retired_view_is_overwritten() {
        let row = || OptionRow {
            label: "label".into(),
            command: Command::Open,
            confirmation: Some("prompt".into()),
        };
        let mut view = View {
            subtitle: "subtitle".into(),
            options: vec![row()],
            note_choices: vec![row()],
            ..chat("status")
        };
        wipe(&mut view);
        assert!(view.text().is_empty());
        assert!(view.assistant.is_none());
        assert!(view.note_choices.is_empty());
    }
}

#[cfg(test)]
mod tests;
