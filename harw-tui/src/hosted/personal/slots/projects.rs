//! Projects of one assistant that have a memory of their own. The rows, the
//! texts and the dialog that creates or changes such a project belong here.
//! The host decides every state, and an unknown one stays a word of its own.
//!
//! No type of this module prints keys, names or IDs.

use std::{sync::Arc, time::Instant};

use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};
use harw_config::UiLanguage;
use harw_protocol::SessionPort;
use harw_protocol::project_memory::{ProjectId, ProjectMemorySettings, ProjectMemoryState};
use harw_protocol::uia::{AssistantInstanceId, AssistantProjectRefusal};
use ratatui::{Frame, layout::Rect, widgets::Clear};

use super::super::PaneEvent;
use crate::app::hosted::projects::{
    ProjectPort,
    panel::{Job, Polled},
};
use crate::hosted::HostedConnector;
use crate::i18n::{current_language, tr_args_for, tr_for};
use crate::project_memory_view::{
    self as memory_view, Loaded, NotDone, ProjectDialog, ProjectSource, Read, ReadFault, Sent,
    Step as DialogStep,
};
use crate::tui_event::TuiEvent;

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    Open,
    Enter {
        project: ProjectId,
    },
    /// Back to the conversation from before the project.
    Leave,
    /// Sent only after the confirmation of its row.
    StartEmpty {
        project: ProjectId,
        /// Revision of the row on display.
        expected: u64,
    },
    New,
    Settings {
        project: ProjectId,
    },
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_projects.title", "Projects")
}

/// The state in words. A normal memory is no project of this list, so its
/// state counts as unknown here.
#[must_use]
pub fn state(language: UiLanguage, state: ProjectMemoryState) -> &'static str {
    let (key, english) = match state {
        ProjectMemoryState::Isolated => ("uia_projects.own", "Own memory"),
        ProjectMemoryState::Locked => ("uia_projects.locked", "Locked"),
        ProjectMemoryState::Deleting => ("uia_projects.deleting", "Being deleted"),
        ProjectMemoryState::Deleted => ("project_memory.mark_deleted", "Memory deleted"),
        ProjectMemoryState::Unavailable => {
            ("project_memory.mark_unavailable", "Memory unavailable")
        }
        ProjectMemoryState::Ordinary | ProjectMemoryState::Unknown => {
            ("project_memory.mark_unknown", "Memory state unknown")
        }
    };
    tr_for(language, key, english)
}

/// One listed project with what this device knows about its conversation.
#[must_use]
pub fn row(
    language: UiLanguage,
    label: &str,
    memory: ProjectMemoryState,
    shown: bool,
    pending: bool,
) -> String {
    let mut row = format!("{label} · {}", state(language, memory));
    if shown {
        row.push_str(" · ");
        row.push_str(tr_for(language, "uia_threads.shown", "On display"));
    }
    if pending {
        row.push_str(" · ");
        row.push_str(tr_for(language, "uia_threads.receipt", "Receipt open"));
    }
    row
}

/// The memory of the project on display for the presence line. `None`: its
/// state is not known, which is never shown as an own memory.
#[must_use]
pub fn header(
    language: UiLanguage,
    current: Option<(ProjectMemoryState, Option<ProjectMemorySettings>)>,
) -> String {
    let (memory, settings) = match current {
        None | Some((ProjectMemoryState::Ordinary | ProjectMemoryState::Unknown, _)) => {
            return tr_for(
                language,
                "uia_projects.state_unknown",
                "Memory state not known",
            )
            .to_owned();
        }
        Some(known) => known,
    };
    let mut parts = vec![state(language, memory)];
    if memory == ProjectMemoryState::Isolated {
        match settings {
            Some(settings) => {
                if settings.read_general {
                    parts.push(tr_for(
                        language,
                        "uia_projects.reads_general",
                        "Reads: general knowledge",
                    ));
                }
                if settings.read_projects {
                    parts.push(tr_for(
                        language,
                        "project_memory.mark_reads_projects",
                        "Reads: other projects",
                    ));
                }
            }
            None => parts.push(tr_for(
                language,
                "project_memory.mark_reads_unknown",
                "Read access unknown",
            )),
        }
    }
    parts.join(" · ")
}

/// Always shown in the conversation of a project, and instead of a message
/// that needs more than this conversation has.
#[must_use]
pub fn limits(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "project_memory.assistant_not_here",
        "This is not available in a project with its own memory yet. Use the general conversation.",
    )
}

/// Above the list.
#[must_use]
pub fn hint(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_projects.hint",
        "What the assistant learns in one of these projects stays there. Choose one to open its conversation.",
    )
}

#[must_use]
pub fn empty(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_projects.empty",
        "No projects with their own memory yet. What the assistant learns in such a project stays there.",
    )
}

/// For a device that may read but not send.
#[must_use]
pub fn read_only(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_projects.read_only",
        "This device can only read the conversations of these projects. It cannot write or change anything.",
    )
}

#[must_use]
pub fn new_project(language: UiLanguage) -> &'static str {
    tr_for(language, "project_memory.option_new", "New project")
}

#[must_use]
pub fn settings(language: UiLanguage, project: &str) -> String {
    tr_args_for(
        language,
        "uia_projects.settings",
        "Settings: {project}",
        &[("project", project)],
    )
}

#[must_use]
pub fn back(language: UiLanguage, conversation: &str) -> String {
    tr_args_for(
        language,
        "uia_projects.back",
        "Back to {conversation}",
        &[("conversation", conversation)],
    )
}

/// Opens the list again.
#[must_use]
pub fn all(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_projects.all", "All projects")
}

/// The row that starts over after a deletion, and what the owner confirms.
#[must_use]
pub fn start_empty(language: UiLanguage, project: &str) -> (String, String) {
    let label = tr_for(
        language,
        "uia_projects.start_empty",
        "Start with empty memory",
    );
    let question = tr_args_for(
        language,
        "uia_projects.ask_start_empty",
        "Start “{project}” with an empty memory? The assistant starts fresh and no longer knows the old messages. You can still read the chat.",
        &[("project", project)],
    );
    (format!("{label} · {project}"), question)
}

/// How one step ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// The project has a new, empty memory.
    Started,
    /// Another device was faster. Nothing was sent again.
    Changed,
    /// This device may not send here.
    Protected,
    /// No answer to an opening. Repeating it is safe.
    Unopened,
    /// The empty memory may exist. It is never started again by itself.
    Unconfirmed,
    Unavailable,
    /// The host has no such function.
    NotOffered,
    /// The host no longer lists this project.
    Gone,
    /// The project has no conversation that could be read.
    NoConversation,
    /// The state of the project is not known to this version.
    StateUnknown,
    /// Projects cannot be created or changed over this connection.
    NoManagement,
    /// The host lists no settings for this project.
    NoSettings,
    Refused(AssistantProjectRefusal),
}

impl Outcome {
    /// Why nothing can be written in a project with this state. `None` for a
    /// memory in use.
    #[must_use]
    pub const fn blocking(state: ProjectMemoryState) -> Option<Self> {
        Some(match state {
            ProjectMemoryState::Isolated => return None,
            ProjectMemoryState::Locked => Self::Refused(AssistantProjectRefusal::Locked),
            ProjectMemoryState::Deleting => Self::Refused(AssistantProjectRefusal::Deleting),
            ProjectMemoryState::Deleted => Self::Refused(AssistantProjectRefusal::Deleted),
            ProjectMemoryState::Unavailable => Self::Refused(AssistantProjectRefusal::Unavailable),
            ProjectMemoryState::Ordinary | ProjectMemoryState::Unknown => Self::StateUnknown,
        })
    }

    #[must_use]
    pub const fn status(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Changed => "changed",
            Self::Protected => "protected",
            Self::Unopened => "unopened",
            Self::Unconfirmed => "unconfirmed",
            Self::Unavailable => "unavailable",
            Self::NotOffered => "not_offered",
            Self::Gone => "gone",
            Self::NoConversation => "no_conversation",
            Self::StateUnknown => "state_unknown",
            Self::NoManagement => "no_management",
            Self::NoSettings => "no_settings",
            Self::Refused(_) => "refused",
        }
    }
}

#[must_use]
pub fn outcome(language: UiLanguage, outcome: Outcome) -> &'static str {
    let (key, english) = match outcome {
        Outcome::Started => (
            "uia_projects.started",
            "The project starts with an empty memory.",
        ),
        Outcome::Changed => (
            "uia_projects.changed",
            "The project changed meanwhile. Nothing was changed here. This is the current list.",
        ),
        Outcome::Protected => (
            "uia_projects.protected",
            "This device may not send here. Nothing was changed.",
        ),
        Outcome::Unopened => (
            "uia_projects.unopened",
            "The server did not answer. You can open it again.",
        ),
        Outcome::Unconfirmed => (
            "uia_projects.unconfirmed",
            "It may already have started. Nothing is sent again. Check the list.",
        ),
        Outcome::Unavailable => (
            "uia_projects.unavailable",
            "The list of projects is unavailable at the moment.",
        ),
        Outcome::NotOffered => (
            "uia_projects.not_offered",
            "This server does not offer projects with their own memory.",
        ),
        Outcome::Gone => (
            "uia_projects.gone",
            "The server does not know this project, or it was removed.",
        ),
        Outcome::NoConversation => (
            "uia_projects.no_conversation",
            "There is no conversation to read in this project yet.",
        ),
        Outcome::StateUnknown => (
            "uia_projects.blocked_unknown",
            "The memory state of this project is not known. Nothing can be written here.",
        ),
        Outcome::NoManagement => (
            "uia_projects.no_management",
            "Projects cannot be created or changed on this server or over this connection.",
        ),
        Outcome::NoSettings => (
            "uia_projects.no_settings",
            "The settings of this project were not found on the server.",
        ),
        Outcome::Refused(reason) => return refusal(language, reason),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn refusal(language: UiLanguage, reason: AssistantProjectRefusal) -> &'static str {
    let (key, english) = match reason {
        AssistantProjectRefusal::Unknown => (
            "uia_projects.gone",
            "The server does not know this project, or it was removed.",
        ),
        AssistantProjectRefusal::Locked => (
            "uia_projects.blocked_locked",
            "This project is locked until you decide about its folder.",
        ),
        AssistantProjectRefusal::Deleting => (
            "uia_projects.blocked_deleting",
            "The memory of this project is being deleted.",
        ),
        AssistantProjectRefusal::Deleted => (
            "uia_projects.blocked_deleted",
            "The memory of this project was deleted. You can still read the chat.",
        ),
        AssistantProjectRefusal::Unavailable => (
            "uia_projects.blocked_unavailable",
            "The memory cannot be checked right now. Nothing was changed.",
        ),
        AssistantProjectRefusal::TooMany => (
            "uia_projects.too_many",
            "There are too many projects with their own memory.",
        ),
    };
    tr_for(language, key, english)
}

/// Where the dialog begins.
pub enum Start {
    New,
    /// A project by the key the host uses.
    Project(String),
}

/// What the driver hands over to create or change a project of one assistant.
/// It holds a connection of its own, which ends with it.
pub struct Manager {
    pub source: Arc<dyn ProjectSource>,
    pub assistant: AssistantInstanceId,
    pub start: Start,
}

/// The projects of `assistant` behind an open connection that offers their
/// management.
#[must_use]
pub fn source(
    connector: Arc<dyn HostedConnector>,
    port: Arc<dyn SessionPort>,
    assistant: AssistantInstanceId,
) -> Arc<dyn ProjectSource> {
    ProjectPort::for_assistant(connector, port, assistant)
}

/// What the pane has to do after an input.
pub(in crate::hosted) enum Step {
    Idle,
    Redraw,
    /// The desk is done. With a project its conversation follows.
    Leave(Option<ProjectId>),
}

/// The project dialog over the resting hosted view.
pub(in crate::hosted) struct Desk {
    source: Arc<dyn ProjectSource>,
    dialog: ProjectDialog,
    reading: Option<(Read, Job<Loaded>)>,
    change: Option<Job<Sent>>,
    area: Option<Rect>,
}

impl Desk {
    /// Needs the runtime of the caller for its background work.
    pub(in crate::hosted) fn open(manager: Manager) -> Self {
        let Manager {
            source,
            assistant,
            start,
        } = manager;
        let language = current_language();
        let (dialog, read) = match start {
            Start::New => (ProjectDialog::new_project(language, ""), None),
            Start::Project(key) => {
                let (dialog, read) = ProjectDialog::project(language, key);
                (dialog, Some(read))
            }
        };
        let mut desk = Self {
            source,
            dialog: dialog.for_assistant(assistant),
            reading: None,
            change: None,
            area: None,
        };
        if let Some(read) = read {
            desk.read(read);
        }
        desk
    }

    fn read(&mut self, read: Read) {
        let work = memory_view::read(Arc::clone(&self.source), read.clone());
        self.reading = Some((read, Job::read(None, work)));
    }

    /// Takes over the answers and an expired question. Returns whether the
    /// desk has to be drawn again.
    pub(in crate::hosted) fn tick(&mut self) -> bool {
        let mut dirty = false;
        if let Some((read, job)) = &mut self.reading {
            let loaded = match job.poll() {
                Polled::Pending => None,
                Polled::Done(loaded) => Some(loaded),
                Polled::Lost => Some(Loaded::failed(read.clone(), ReadFault::Failed)),
            };
            if let Some(loaded) = loaded {
                self.reading = None;
                dirty |= self.dialog.loaded(loaded);
            }
        }
        if let Some(job) = &mut self.change {
            match job.poll() {
                Polled::Pending => {}
                Polled::Done(sent) => {
                    self.change = None;
                    self.dialog.sent(sent);
                    dirty = true;
                }
                Polled::Lost => {
                    self.change = None;
                    self.dialog.lost();
                    dirty = true;
                }
            }
        }
        dirty | self.dialog.tick(jiff::Timestamp::now())
    }

    pub(in crate::hosted) fn event(&mut self, event: PaneEvent) -> Step {
        self.event_at(event, Instant::now())
    }

    /// `at` is when the terminal delivered the event.
    pub(in crate::hosted) fn event_at(&mut self, event: PaneEvent, at: Instant) -> Step {
        let event = match event {
            PaneEvent::Key(key) => TuiEvent::Key(key),
            PaneEvent::Paste(text) => TuiEvent::Paste(text),
            PaneEvent::Wheel { up } => TuiEvent::Mouse(MouseEvent {
                kind: if up {
                    MouseEventKind::ScrollUp
                } else {
                    MouseEventKind::ScrollDown
                },
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
        };
        match self.dialog.input(&event, at) {
            DialogStep::Ignored => Step::Idle,
            DialogStep::Redraw => Step::Redraw,
            DialogStep::Close => Step::Leave(None),
            DialogStep::Read(read) => {
                self.read(read);
                Step::Redraw
            }
            DialogStep::Send(change) => {
                if self.change.is_some() {
                    // The dialog waits for the running one, so this never
                    // happens. It is refused rather than sent beside it.
                    self.dialog
                        .sent(Sent::not_done(change, NotDone::OpenReceipt));
                } else {
                    let work = memory_view::send(Arc::clone(&self.source), change);
                    self.change = Some(Job::change(None, work));
                }
                Step::Redraw
            }
            DialogStep::OpenChat { project, .. } => match project {
                Some(project) => Step::Leave(Some(project)),
                None => Step::Idle,
            },
        }
    }

    pub(in crate::hosted) fn render(&mut self, frame: &mut Frame<'_>, area: Rect) {
        if self.area.replace(area) != Some(area) {
            self.dialog.resized();
        }
        frame.render_widget(Clear, area);
        let theme = crate::style::detect_theme();
        self.dialog.render(area, frame.buffer_mut(), theme);
        self.dialog.did_draw(true);
    }

    /// A change runs, or how it ended is on display.
    pub(in crate::hosted) fn busy(&self) -> bool {
        self.change.is_some() || self.dialog.shows_result()
    }

    /// Ends the desk and its connection. A change that was sent goes on.
    pub(in crate::hosted) fn close(self) -> Option<Running> {
        self.change.map(Running)
    }
}

/// A change whose desk was closed. It is neither ended nor sent again.
pub(in crate::hosted) struct Running(Job<Sent>);

impl Running {
    /// Its end in one line, once.
    pub(in crate::hosted) fn poll(&mut self) -> Option<String> {
        let language = current_language();
        match self.0.poll() {
            Polled::Pending => None,
            Polled::Done(sent) => Some(sent.assistant_notice(language)),
            Polled::Lost => Some(memory_view::assistant_lost_notice(language)),
        }
    }
}

/// Why a second desk does not open beside a running change.
pub(in crate::hosted) fn still_running() -> &'static str {
    tr_for(
        current_language(),
        "project_memory.still_running",
        "A project change is still running. Its result is reported here.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    type Catalog = BTreeMap<String, BTreeMap<String, String>>;

    const ENGLISH: UiLanguage = UiLanguage::English;

    fn catalog() -> serde_json::Result<Catalog> {
        serde_json::from_str(include_str!("../../../locales/uia_projects.json"))
    }

    /// Every key of this catalog in the sources with the English text that
    /// follows it.
    fn used() -> BTreeMap<&'static str, &'static str> {
        [
            include_str!("projects.rs"),
            include_str!("../../../project_memory_view/present.rs"),
        ]
        .into_iter()
        .flat_map(|source| source.split("\"uia_projects.").skip(1))
        .filter_map(|rest| {
            let (name, rest) = rest.split_once('"')?;
            let rest = rest.trim_start_matches(|c: char| c == ',' || c.is_whitespace());
            let (english, _) = rest.strip_prefix('"')?.split_once('"')?;
            Some((name, english))
        })
        .filter(|(name, _)| {
            !name.is_empty() && name.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
        })
        .collect()
    }

    fn arguments(text: &str) -> BTreeSet<&str> {
        text.split('{')
            .skip(1)
            .filter_map(|part| Some(part.split_once('}')?.0))
            .collect()
    }

    #[test]
    fn the_english_text_is_the_one_of_the_catalog() -> serde_json::Result<()> {
        let catalog = catalog()?;
        let used = used();
        assert_eq!(used.len(), catalog.len());
        for (name, english) in used {
            let texts = catalog.get(&format!("uia_projects.{name}"));
            let known = texts.and_then(|texts| texts.get("en"));
            assert_eq!(known.map(String::as_str), Some(english), "{name}");
        }
        Ok(())
    }

    #[test]
    fn every_language_has_every_text_with_the_same_arguments() -> serde_json::Result<()> {
        let codes: BTreeSet<_> = UiLanguage::ALL.map(UiLanguage::as_str).into();
        for (key, texts) in catalog()? {
            let known: BTreeSet<_> = texts.keys().map(String::as_str).collect();
            assert_eq!(known, codes, "{key}");
            let wanted = texts.get("en").map(|text| arguments(text));
            for (code, text) in &texts {
                assert!(!text.trim().is_empty(), "{key} {code}");
                assert_eq!(Some(arguments(text)), wanted, "{key} {code}");
            }
        }
        Ok(())
    }

    #[test]
    fn every_state_has_its_own_words() {
        let states = [
            ProjectMemoryState::Isolated,
            ProjectMemoryState::Locked,
            ProjectMemoryState::Deleting,
            ProjectMemoryState::Deleted,
            ProjectMemoryState::Unavailable,
            ProjectMemoryState::Unknown,
        ];
        let words: BTreeSet<_> = states.map(|memory| state(ENGLISH, memory)).into();
        assert_eq!(words.len(), states.len());
        assert_eq!(
            state(ENGLISH, ProjectMemoryState::Ordinary),
            state(ENGLISH, ProjectMemoryState::Unknown)
        );
        for memory in states {
            let writes = memory == ProjectMemoryState::Isolated;
            assert_eq!(Outcome::blocking(memory).is_none(), writes);
        }
    }

    #[test]
    fn a_row_names_what_this_device_knows() {
        let text = |shown, pending| {
            row(
                ENGLISH,
                "Garden",
                ProjectMemoryState::Isolated,
                shown,
                pending,
            )
        };
        assert_eq!(text(false, false), "Garden · Own memory");
        assert_eq!(text(true, false), "Garden · Own memory · On display");
        assert_eq!(text(false, true), "Garden · Own memory · Receipt open");
        assert_eq!(
            text(true, true),
            "Garden · Own memory · On display · Receipt open"
        );
    }

    #[test]
    fn the_header_never_guesses_a_memory() {
        let settings = |read_general, read_projects| ProjectMemorySettings {
            read_general,
            include_unknown_origin: false,
            read_projects,
            released: true,
        };
        let own = |general, projects| {
            header(
                ENGLISH,
                Some((
                    ProjectMemoryState::Isolated,
                    Some(settings(general, projects)),
                )),
            )
        };
        assert_eq!(own(false, false), "Own memory");
        assert_eq!(own(true, false), "Own memory · Reads: general knowledge");
        assert_eq!(own(false, true), "Own memory · Reads: other projects");
        assert_eq!(
            own(true, true),
            "Own memory · Reads: general knowledge · Reads: other projects"
        );
        assert_eq!(
            header(ENGLISH, Some((ProjectMemoryState::Isolated, None))),
            "Own memory · Read access unknown"
        );
        assert_eq!(
            header(ENGLISH, Some((ProjectMemoryState::Locked, None))),
            "Locked"
        );
        for unknown in [
            None,
            Some((ProjectMemoryState::Unknown, None)),
            Some((ProjectMemoryState::Ordinary, Some(settings(true, true)))),
        ] {
            assert_eq!(header(ENGLISH, unknown), "Memory state not known");
        }
    }

    #[test]
    fn an_unclear_end_is_told_neither_as_done_nor_as_refused() {
        let unopened = outcome(ENGLISH, Outcome::Unopened);
        assert!(unopened.contains("You can open it again"));
        let unconfirmed = outcome(ENGLISH, Outcome::Unconfirmed);
        assert!(unconfirmed.contains("may already have started"));
        assert!(unconfirmed.contains("Nothing is sent again"));
    }
}
