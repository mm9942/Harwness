//! Projects and their memory as a dialog: list, view, create, settings,
//! release, link a folder again and delete.
//!
//! The dialog knows no transport. It asks its owner for one [`Step`] at a time
//! and gets the answer of a [`ProjectSource`] back. A change leaves the dialog
//! only from a preview and only by an explicit choice; the confirmation the
//! host may ask for is answered by a second one. Whatever happens after
//! sending, the dialog never sends the same change again: an unknown outcome
//! offers only to read.
//!
//! None of these types print keys, names, IDs or confirmations: they have no
//! `Debug`, and nothing here is logged.
//!
//! The projects come from a host behind a connection or, for a chat that was
//! started in the terminal, from this machine. Only the texts differ.
//!
//! For a personal assistant every request names that assistant, and the dialog
//! has no list: the assistant lists its projects itself.

mod present;
#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use harw_config::UiLanguage;
use harw_protocol::PortError;
use harw_protocol::project_memory::{
    MAX_SELECTED_SOURCES, ProjectConfirmation, ProjectCreateParams, ProjectCreateRefusal,
    ProjectCreateResult, ProjectFolderDecision, ProjectId, ProjectMemoryBadge,
    ProjectMemoryChallenge, ProjectMemoryChange, ProjectMemoryChoice, ProjectMemoryDeleteParams,
    ProjectMemoryRelinkParams, ProjectMemorySettings, ProjectMemorySource,
    ProjectMemorySourcesResult, ProjectMemoryState, ProjectMemoryTarget, ProjectMemoryUpdateParams,
    ProjectMemoryView, ProjectSourceSelection,
};
use harw_protocol::session_wire::{NO_PROJECT_KEY, ProjectsResult};
use harw_protocol::uia::AssistantInstanceId;
use harw_types::SessionId;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

pub(crate) use present::{assistant_lost_notice, lost_notice};

use crate::app::approval_dialog_key_is_armed;
use crate::choice_dialog::{ChoiceAction, ChoiceDialog};
use crate::dialog_frame::{MIN_LAYOUT_HEIGHT, MIN_LAYOUT_WIDTH};
use crate::style::Theme;
use crate::tui_event::TuiEvent;

/// Most projects the list keeps.
const MAX_ROWS: usize = 500;
/// Limit of the host for a project name.
const MAX_NAME_BYTES: usize = 256;

/// The answer of a [`ProjectSource`] that is still being worked out.
pub type SourceFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Why something could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadFault {
    Denied,
    Missing,
    Busy,
    NoConnection,
    Failed,
}

/// Why a change was certainly not made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotDone {
    NoConnection,
    /// Another change is running, or its outcome was not reviewed yet.
    OpenReceipt,
    /// The own enrollment could not be confirmed.
    Enrolment,
    Denied,
    Missing,
    Busy,
    Invalid,
}

/// What the host answered to a change.
pub struct Answer<T> {
    pub value: T,
    /// The local receipt of the change still waits for a review.
    pub receipt_open: bool,
}

/// What a source on this machine knows about its own place.
#[derive(Clone, Default)]
pub struct LocalPlace {
    /// Key of the project the running chat works in.
    pub current: Option<String>,
    /// Folder in which a new project gets its own folder, for display.
    pub parent: Option<String>,
}

/// Where projects are read and changed. An uncertain outcome is always
/// `Unknown` and never an error. [`Answer::receipt_open`] is true only when a
/// receipt of the journal really waits; a source on this machine has none.
pub trait ProjectSource: Send + Sync {
    /// `None` for a source behind a connection.
    fn local(&self) -> Option<LocalPlace> {
        None
    }

    /// The exact command that starts a chat in this project. Only a local
    /// source has one; the running chat never changes its project.
    fn start_command(&self, _key: String) -> SourceFuture<'_, Option<String>> {
        Box::pin(std::future::ready(None))
    }

    fn projects(
        &self,
        cursor: Option<String>,
    ) -> SourceFuture<'_, Result<ProjectsResult, ReadFault>>;
    fn view(&self, key: String) -> SourceFuture<'_, Result<ProjectMemoryView, ReadFault>>;
    fn sources(
        &self,
        key: String,
    ) -> SourceFuture<'_, Result<ProjectMemorySourcesResult, ReadFault>>;
    fn create(
        &self,
        params: ProjectCreateParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectCreateResult>, NotDone>>;
    fn update(
        &self,
        params: ProjectMemoryUpdateParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>>;
    fn relink(
        &self,
        params: ProjectMemoryRelinkParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>>;
    fn delete(
        &self,
        params: ProjectMemoryDeleteParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>>;
}

/// One change exactly as it is sent.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Change {
    Create(ProjectCreateParams),
    Update(ProjectMemoryUpdateParams),
    Relink(ProjectMemoryRelinkParams),
    Delete(ProjectMemoryDeleteParams),
}

impl Change {
    /// The same change with the confirmation of the host.
    fn confirmed(self, confirmation: ProjectConfirmation) -> Self {
        self.with_confirmation(Some(confirmation))
    }

    fn with_confirmation(mut self, confirmation: Option<ProjectConfirmation>) -> Self {
        let slot = match &mut self {
            Self::Create(params) => &mut params.confirmation,
            Self::Update(params) => &mut params.confirmation,
            Self::Relink(params) => &mut params.confirmation,
            Self::Delete(params) => &mut params.confirmation,
        };
        *slot = confirmation;
        self
    }

    fn validate(&self) -> Result<(), PortError> {
        match self {
            Self::Create(params) => params.validate(),
            Self::Update(params) => params.validate(),
            Self::Relink(params) => params.validate(),
            Self::Delete(params) => params.validate(),
        }
    }

    /// What shows the result: the project, or the list for a new one.
    fn afterwards(&self) -> Read {
        let key = match self {
            Self::Create(_) => return Read::List { cursor: None },
            Self::Update(params) => &params.target.project_key,
            Self::Relink(params) => &params.project_key,
            Self::Delete(params) => &params.target.project_key,
        };
        Read::Project { key: key.clone() }
    }
}

/// One thing to read. Reading changes nothing and may be dropped halfway.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Read {
    List { cursor: Option<String> },
    Project { key: String },
}

/// The answer to one [`Read`].
pub(crate) struct Loaded {
    read: Read,
    found: Found,
}

enum Found {
    Projects(ProjectsResult),
    /// Without sources when these could not be read.
    Project(Box<ProjectMemoryView>, Option<Vec<ProjectMemorySource>>),
    Fault(ReadFault),
}

impl Loaded {
    pub(crate) fn failed(read: Read, fault: ReadFault) -> Self {
        Self {
            read,
            found: Found::Fault(fault),
        }
    }
}

/// Reads once. Ends early without harm when it is dropped.
pub(crate) async fn read(source: Arc<dyn ProjectSource>, read: Read) -> Loaded {
    let found = match &read {
        Read::List { cursor } => match source.projects(cursor.clone()).await {
            Ok(page) => Found::Projects(page),
            Err(fault) => Found::Fault(fault),
        },
        Read::Project { key } => match source.view(key.clone()).await {
            Ok(view) if view.project_key == *key => {
                let choosable = matches!(
                    view.state,
                    ProjectMemoryState::Ordinary | ProjectMemoryState::Isolated
                );
                let sources = if choosable {
                    source.sources(key.clone()).await.ok()
                } else {
                    None
                };
                Found::Project(Box::new(view), sources.map(|reply| reply.sources))
            }
            Ok(_) => Found::Fault(ReadFault::Failed),
            Err(fault) => Found::Fault(fault),
        },
    };
    Loaded { read, found }
}

enum Reply {
    Created(ProjectCreateResult),
    Changed(ProjectMemoryChange),
}

/// A change that was handed to the source once, and what came of it.
pub(crate) struct Sent {
    /// Without the used confirmation.
    change: Change,
    answer: Result<Answer<Reply>, NotDone>,
}

/// Hands `change` to the source exactly once.
pub(crate) async fn send(source: Arc<dyn ProjectSource>, change: Change) -> Sent {
    let answer = match change.clone() {
        Change::Create(params) => source.create(params).await.map(|answer| Answer {
            value: Reply::Created(answer.value),
            receipt_open: answer.receipt_open,
        }),
        Change::Update(params) => changed(source.update(params).await),
        Change::Relink(params) => changed(source.relink(params).await),
        Change::Delete(params) => changed(source.delete(params).await),
    };
    Sent {
        change: change.with_confirmation(None),
        answer,
    }
}

fn changed(answer: Result<Answer<ProjectMemoryChange>, NotDone>) -> Result<Answer<Reply>, NotDone> {
    answer.map(|answer| Answer {
        value: Reply::Changed(answer.value),
        receipt_open: answer.receipt_open,
    })
}

/// The end of a change.
enum Outcome {
    Created {
        key: String,
        label: String,
        session: Option<SessionId>,
        /// Only with an isolated memory.
        project: Option<ProjectId>,
    },
    Applied {
        /// The memory is gone. Going on needs a new, empty one.
        deleted: bool,
    },
    Refused {
        reason: ProjectCreateRefusal,
        existing: Option<String>,
    },
    Conflict,
    Unavailable,
    NotDone(NotDone),
    Unknown,
}

/// A change that has an end, or one the host wants to have confirmed.
enum Ended {
    Outcome(Outcome, bool),
    Confirm(ProjectMemoryChallenge),
}

impl Sent {
    /// A change that never reached a source.
    pub(crate) fn not_done(change: Change, reason: NotDone) -> Self {
        Self {
            change: change.with_confirmation(None),
            answer: Err(reason),
        }
    }

    fn end(self) -> (Change, Ended) {
        let (value, open) = match self.answer {
            Ok(answer) => (answer.value, answer.receipt_open),
            Err(reason) => {
                let ended = Ended::Outcome(Outcome::NotDone(reason), false);
                return (self.change, ended);
            }
        };
        let outcome = match value {
            Reply::Created(ProjectCreateResult::Created { memory, session_id }) => {
                let isolated = memory.state == ProjectMemoryState::Isolated;
                Outcome::Created {
                    key: memory.project_key,
                    label: memory.label,
                    session: session_id,
                    project: memory.project_id.filter(|_| isolated),
                }
            }
            Reply::Created(ProjectCreateResult::Refused { reason, existing }) => Outcome::Refused {
                reason,
                existing: existing.map(|project| project.label),
            },
            Reply::Created(ProjectCreateResult::ConfirmationRequired { challenge })
            | Reply::Changed(ProjectMemoryChange::ConfirmationRequired { challenge }) => {
                return (self.change, Ended::Confirm(challenge));
            }
            Reply::Created(ProjectCreateResult::Unknown)
            | Reply::Changed(ProjectMemoryChange::Unknown) => Outcome::Unknown,
            // The view is read again: a separate folder answers with the
            // revision of another project.
            Reply::Changed(ProjectMemoryChange::Applied { memory }) => Outcome::Applied {
                deleted: matches!(&self.change, Change::Delete(_))
                    && memory.state == ProjectMemoryState::Deleted,
            },
            Reply::Changed(ProjectMemoryChange::Conflict { .. }) => Outcome::Conflict,
            Reply::Changed(ProjectMemoryChange::Unavailable) => Outcome::Unavailable,
        };
        (self.change, Ended::Outcome(outcome, open))
    }

    /// Whether projects may look different now.
    pub(crate) fn may_have_changed(&self) -> bool {
        matches!(
            &self.answer,
            Ok(Answer {
                value: Reply::Created(
                    ProjectCreateResult::Created { .. } | ProjectCreateResult::Unknown
                ) | Reply::Changed(
                    ProjectMemoryChange::Applied { .. } | ProjectMemoryChange::Unknown
                ),
                ..
            })
        )
    }
}

/// What the owner of the dialog has to do after an event.
pub(crate) enum Step {
    Ignored,
    Redraw,
    Close,
    Read(Read),
    /// To be sent exactly once.
    Send(Change),
    /// The first chat of a project that was just created. The key is the one
    /// the host returned.
    OpenChat {
        key: String,
        session: Option<SessionId>,
        /// The project whose conversation a personal assistant opens.
        project: Option<ProjectId>,
    },
}

/// One project of the list.
struct Row {
    key: String,
    label: String,
    path_hint: Option<String>,
    /// `None`: the host makes no statement. That is not the normal memory.
    memory: Option<ProjectMemoryBadge>,
}

#[derive(Default)]
struct List {
    rows: Vec<Row>,
    next: Option<String>,
    /// False: not read yet, or a change was sent since.
    current: bool,
    /// There are more projects than the list keeps.
    full: bool,
}

/// The project on the screen.
struct Detail {
    view: Box<ProjectMemoryView>,
    sources: Option<Vec<ProjectMemorySource>>,
}

/// One line of the source selection.
struct SourceRow {
    choice: ProjectSourceSelection,
    /// `None`: selected earlier, but no longer offered.
    label: Option<String>,
}

impl Detail {
    /// Empty when the sources could not be read: then nothing is known about
    /// the selected ones and nothing can be chosen.
    fn source_rows(&self) -> Vec<SourceRow> {
        let Some(sources) = &self.sources else {
            return Vec::new();
        };
        let offered: Vec<SourceRow> = sources
            .iter()
            .filter(|source| Some(&source.project_id) != self.view.project_id.as_ref())
            .map(|source| SourceRow {
                choice: ProjectSourceSelection {
                    project_id: source.project_id.clone(),
                    release_epoch: source.release_epoch,
                },
                label: Some(source.label.clone()),
            })
            .collect();
        self.view
            .selected
            .iter()
            .filter(|pin| offered.iter().all(|row| row.choice != **pin))
            .map(|pin| SourceRow {
                choice: pin.clone(),
                label: None,
            })
            .collect::<Vec<_>>()
            .into_iter()
            .chain(offered)
            .collect()
    }

    /// A normal project has only a selection of released projects.
    fn has_settings(&self) -> bool {
        match self.view.state {
            ProjectMemoryState::Isolated => self.view.settings.is_some(),
            ProjectMemoryState::Ordinary => !self.source_rows().is_empty(),
            _ => false,
        }
    }

    fn can_relink(&self) -> bool {
        self.view.state == ProjectMemoryState::Locked
            && self.view.project_id.is_some()
            && self.view.revision > 0
    }

    fn can_delete(&self) -> bool {
        self.view.state == ProjectMemoryState::Isolated
            && self.view.project_id.is_some()
            && self.view.part_id.is_some()
    }
}

/// A new project before its preview.
#[derive(Default)]
struct CreateDraft {
    name: String,
    isolated: bool,
    read_general: bool,
    read_projects: bool,
    released: bool,
}

/// Changed settings of the project on the screen before their preview.
struct SettingsDraft {
    read_general: bool,
    include_unknown_origin: bool,
    read_projects: bool,
    released: bool,
    sources: Vec<ProjectSourceSelection>,
}

impl SettingsDraft {
    fn of(view: &ProjectMemoryView) -> Self {
        let settings = view.settings;
        Self {
            read_general: settings.is_some_and(|now| now.read_general),
            include_unknown_origin: settings.is_some_and(|now| now.include_unknown_origin),
            read_projects: settings.is_some_and(|now| now.read_projects),
            released: settings.is_some_and(|now| now.released),
            sources: view.selected.clone(),
        }
    }

    /// Selects or removes one source. The same project at another release
    /// takes the place of the old selection. False at the limit.
    fn toggle(&mut self, choice: &ProjectSourceSelection) -> bool {
        if let Some(index) = self.sources.iter().position(|chosen| chosen == choice) {
            self.sources.remove(index);
            return true;
        }
        let others = self
            .sources
            .iter()
            .filter(|chosen| chosen.project_id != choice.project_id)
            .count();
        if others >= MAX_SELECTED_SOURCES {
            return false;
        }
        self.sources
            .retain(|chosen| chosen.project_id != choice.project_id);
        self.sources.push(choice.clone());
        true
    }

    /// Only what differs from the view that was read. `None`: nothing does.
    fn params(
        &self,
        view: &ProjectMemoryView,
        assistant: Option<&AssistantInstanceId>,
    ) -> Option<ProjectMemoryUpdateParams> {
        let switch = |wanted: bool, now: fn(&ProjectMemorySettings) -> bool| {
            view.settings
                .as_ref()
                .and_then(|settings| (wanted != now(settings)).then_some(wanted))
        };
        let same_sources = self.sources.len() == view.selected.len()
            && self
                .sources
                .iter()
                .all(|source| view.selected.contains(source));
        let params = ProjectMemoryUpdateParams {
            target: target(view, assistant),
            project_id: view.project_id.clone(),
            expected_revision: view.revision,
            read_general: switch(self.read_general, |now| now.read_general),
            include_unknown_origin: switch(self.include_unknown_origin, |now| {
                now.include_unknown_origin
            }),
            read_projects: switch(self.read_projects, |now| now.read_projects),
            released: switch(self.released, |now| now.released),
            sources: (!same_sources).then(|| self.sources.clone()),
            confirmation: None,
        };
        let changes = params.read_general.is_some()
            || params.include_unknown_origin.is_some()
            || params.read_projects.is_some()
            || params.released.is_some()
            || params.sources.is_some();
        changes.then_some(params)
    }
}

/// Names the personal assistant of the dialog. `None` is the assistant of the
/// connection itself.
fn target(
    view: &ProjectMemoryView,
    assistant: Option<&AssistantInstanceId>,
) -> ProjectMemoryTarget {
    ProjectMemoryTarget {
        project_key: view.project_key.clone(),
        instance_id: assistant.cloned(),
    }
}

enum Stage {
    Loading(Read),
    Unread(Read, ReadFault),
    List,
    Detail,
    Create,
    Settings,
    Relink,
    Delete,
    Preview,
    Sending,
    Confirm(ProjectMemoryChallenge),
    Result {
        outcome: Outcome,
        receipt_open: bool,
        again: Read,
    },
}

/// One line about the last step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Note {
    NameInvalid,
    NothingToChange,
    /// The change does not pass the checks of the protocol.
    Invalid,
    SourceLimit,
    Expired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    Close,
    Back,
    Again,
    New,
    /// Back to the form of a project that was not created.
    Form,
    Project(usize),
    More,
    Settings,
    Relink,
    Delete,
    Memory(ProjectMemoryChoice),
    ReadGeneral,
    UnknownOrigin,
    ReadProjects,
    Released,
    Source(usize),
    Decide(ProjectFolderDecision),
    /// Deletes the chats together with the memory.
    DeleteChats,
    Continue,
    /// Sends the change on the screen.
    Send,
    OpenChat,
}

pub(crate) struct ProjectDialog {
    language: UiLanguage,
    /// Set for projects on this machine; they have texts of their own.
    local: Option<LocalPlace>,
    /// Set for the projects of one personal assistant. Its dialog has no list.
    assistant: Option<AssistantInstanceId>,
    stage: Stage,
    note: Option<Note>,
    list: List,
    detail: Option<Detail>,
    create: CreateDraft,
    settings: Option<SettingsDraft>,
    /// The project name as typed for the deletion.
    typed: String,
    /// Off until the owner also wants to delete the chats.
    delete_chats: bool,
    /// The change of the preview. It leaves this place when it is sent.
    change: Option<Change>,
    /// What the change does, as the preview and the confirmation show it.
    effect: Vec<String>,
    /// What to read after the change that was sent.
    again: Option<Read>,
    dialog: ChoiceDialog,
    /// One per option of the dialog, in the same order.
    picks: Vec<Pick>,
    /// Since when the step is readable. Earlier keys do not count.
    shown: Cell<Option<Instant>>,
    drawn: Cell<bool>,
    /// The terminal is too small to show the step completely.
    small: Cell<bool>,
}

impl ProjectDialog {
    /// The list of projects.
    pub(crate) fn list(language: UiLanguage) -> (Self, Read) {
        Self::reading(language, Read::List { cursor: None })
    }

    /// One project by the key the host uses.
    pub(crate) fn project(language: UiLanguage, key: String) -> (Self, Read) {
        Self::reading(language, Read::Project { key })
    }

    /// The form for a new project.
    pub(crate) fn new_project(language: UiLanguage, name: &str) -> Self {
        let mut dialog = Self::new(language, Stage::Create);
        push_name(&mut dialog.create.name, name.trim());
        dialog.refresh(None);
        dialog
    }

    fn reading(language: UiLanguage, read: Read) -> (Self, Read) {
        (Self::new(language, Stage::Loading(read.clone())), read)
    }

    fn new(language: UiLanguage, stage: Stage) -> Self {
        let mut dialog = Self {
            language,
            local: None,
            assistant: None,
            stage,
            note: None,
            list: List::default(),
            detail: None,
            create: CreateDraft::default(),
            settings: None,
            typed: String::new(),
            delete_chats: false,
            change: None,
            effect: Vec::new(),
            again: None,
            dialog: ChoiceDialog::new("", None, Vec::new()),
            picks: Vec::new(),
            shown: Cell::new(None),
            drawn: Cell::new(false),
            small: Cell::new(false),
        };
        dialog.rebuild(0);
        dialog
    }

    /// Uses the place of a source on this machine for the texts.
    pub(crate) fn at(mut self, local: Option<LocalPlace>) -> Self {
        self.local = local;
        self.refresh(None);
        self
    }

    /// Reads and changes the memory of this personal assistant.
    pub(crate) fn for_assistant(mut self, assistant: AssistantInstanceId) -> Self {
        self.assistant = Some(assistant);
        self.refresh(None);
        self
    }

    // -- the step on the screen ------------------------------------------

    /// Shows another step with the option `selected`. It counts as unread.
    fn enter_at(&mut self, stage: Stage, note: Option<Note>, selected: usize) {
        self.stage = stage;
        self.note = note;
        self.shown.set(None);
        self.rebuild(selected);
    }

    fn enter(&mut self, stage: Stage) -> Step {
        self.enter_at(stage, None, 0);
        Step::Redraw
    }

    fn rebuild(&mut self, selected: usize) {
        let (dialog, picks) = self.present();
        self.dialog = dialog.with_selected(selected);
        self.picks = picks;
    }

    /// The same step with other content. The marked option stays the same.
    fn refresh(&mut self, marked: Option<Pick>) {
        let (dialog, picks) = self.present();
        if picks.len() == self.picks.len() {
            self.dialog.refresh_owned_presentation(dialog);
            self.picks = picks;
        } else {
            let selected = marked.and_then(|pick| picks.iter().position(|other| *other == pick));
            self.dialog = dialog.with_selected(selected.unwrap_or(0));
            self.picks = picks;
        }
    }

    fn remark(&mut self, note: Note) -> Step {
        self.note = Some(note);
        self.refresh(None);
        Step::Redraw
    }

    pub(crate) fn render(&self, area: Rect, buf: &mut Buffer, theme: Theme) {
        self.dialog.render(area, buf, theme);
        let readable = area.width >= MIN_LAYOUT_WIDTH && area.height >= MIN_LAYOUT_HEIGHT;
        self.drawn.set(readable);
        self.small.set(!readable);
    }

    /// A frame was shown. Without the dialog on it the step has to be read
    /// again.
    pub(crate) fn did_draw(&self, visible: bool) {
        let shown = (self.drawn.replace(false) && visible)
            .then(|| self.shown.get().unwrap_or_else(Instant::now));
        self.shown.set(shown);
    }

    /// The size changed, so the step counts as unread.
    pub(crate) fn resized(&self) {
        self.shown.set(None);
    }

    /// Until when the question on the screen can be confirmed.
    pub(crate) fn expires_at(&self) -> Option<jiff::Timestamp> {
        match &self.stage {
            Stage::Confirm(challenge) => Some(challenge.expires_at),
            _ => None,
        }
    }

    /// How a change ended is on the screen.
    pub(crate) fn shows_result(&self) -> bool {
        matches!(self.stage, Stage::Result { .. })
    }

    /// Leaves a confirmation whose time is over. Nothing is sent.
    pub(crate) fn tick(&mut self, now: jiff::Timestamp) -> bool {
        let over = matches!(&self.stage, Stage::Confirm(challenge) if challenge.expires_at <= now);
        if over {
            self.enter_at(Stage::Preview, Some(Note::Expired), 0);
        }
        over
    }

    // -- answers ---------------------------------------------------------

    /// Takes the answer to the read that is on the screen; others are late.
    pub(crate) fn loaded(&mut self, loaded: Loaded) -> bool {
        if !matches!(&self.stage, Stage::Loading(read) if *read == loaded.read) {
            return false;
        }
        match loaded.found {
            Found::Fault(fault) => {
                self.enter(Stage::Unread(loaded.read, fault));
            }
            // The view of another assistant is never shown as the one asked for.
            Found::Project(view, _)
                if self.assistant.is_some() && view.instance_id != self.assistant =>
            {
                self.enter(Stage::Unread(loaded.read, ReadFault::Failed));
            }
            Found::Project(view, sources) => {
                self.detail = Some(Detail { view, sources });
                self.enter(Stage::Detail);
            }
            Found::Projects(page) => {
                let cursor = match loaded.read {
                    Read::List { cursor } => cursor,
                    Read::Project { .. } => None,
                };
                let first = self.list.add(page, cursor.as_deref());
                self.enter_at(Stage::List, None, first);
            }
        }
        true
    }

    /// Takes the end of the change that was sent.
    pub(crate) fn sent(&mut self, sent: Sent) {
        if !matches!(self.stage, Stage::Sending) {
            return;
        }
        match sent.end() {
            (change, Ended::Confirm(challenge)) => {
                self.change = Some(change);
                self.enter(Stage::Confirm(challenge));
            }
            (_, Ended::Outcome(outcome, receipt_open)) => self.finish(outcome, receipt_open),
        }
    }

    /// The work of the sent change ended without an answer.
    pub(crate) fn lost(&mut self) {
        if matches!(self.stage, Stage::Sending) {
            // Only a change behind a connection has a receipt.
            let open = self.local.is_none();
            self.finish(Outcome::Unknown, open);
        }
    }

    fn finish(&mut self, outcome: Outcome, receipt_open: bool) {
        // What was read before is outdated, and no draft survives on it.
        self.list.current = false;
        self.detail = None;
        self.settings = None;
        self.typed.clear();
        self.delete_chats = false;
        self.effect.clear();
        self.change = None;
        let again = self.again.take().unwrap_or(Read::List { cursor: None });
        self.enter(Stage::Result {
            outcome,
            receipt_open,
            again,
        });
    }

    // -- input -----------------------------------------------------------

    /// `at` is when the terminal delivered the event.
    pub(crate) fn input(&mut self, event: &TuiEvent, at: Instant) -> Step {
        let key = match event {
            TuiEvent::Key(key) => *key,
            TuiEvent::Mouse(mouse) => {
                return if self.dialog.scroll_wheel(mouse.kind) {
                    Step::Redraw
                } else {
                    Step::Ignored
                };
            }
            TuiEvent::Paste(text) => return self.paste(text, at),
            TuiEvent::Resize(..) | TuiEvent::Draw => return Step::Ignored,
        };
        if key.kind != KeyEventKind::Press {
            return Step::Ignored;
        }
        let close = key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'C' | 'd' | 'D'));
        if !self.armed(key, at) {
            // Without room for the text nothing can be chosen, only left.
            return match key.code {
                _ if !self.small.get() => Step::Ignored,
                _ if close => Step::Close,
                KeyCode::Esc => self.back(),
                _ => Step::Ignored,
            };
        }
        if close {
            return Step::Close;
        }
        match key.code {
            KeyCode::Char(letter) => {
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                if control || key.modifiers.contains(KeyModifiers::ALT) {
                    return if control && matches!(letter, 'u' | 'U') {
                        self.edit(|text| text.clear())
                    } else {
                        Step::Ignored
                    };
                }
                match self.stage {
                    Stage::Create | Stage::Delete => {
                        return self.edit(|text| push_name(text, letter.encode_utf8(&mut [0; 4])));
                    }
                    // These steps are never answered by a character.
                    Stage::Preview | Stage::Confirm(_) | Stage::Sending => return Step::Ignored,
                    _ => {}
                }
            }
            KeyCode::Backspace => {
                return self.edit(|text| {
                    text.pop();
                });
            }
            _ => {}
        }
        match self.dialog.handle_key(key) {
            ChoiceAction::Stay => Step::Redraw,
            ChoiceAction::Cancel => self.back(),
            ChoiceAction::Chosen(index) => match self.picks.get(index).copied() {
                Some(pick) => self.choose(pick),
                None => Step::Ignored,
            },
        }
    }

    fn armed(&self, key: KeyEvent, at: Instant) -> bool {
        self.shown.get().is_some_and(|shown| {
            approval_dialog_key_is_armed(key, at.saturating_duration_since(shown))
        })
    }

    /// Only the name of a new project takes pasted text. The name that
    /// confirms a deletion has to be typed.
    fn paste(&mut self, text: &str, at: Instant) -> Step {
        let key = KeyEvent::new(KeyCode::Null, KeyModifiers::NONE);
        if !matches!(self.stage, Stage::Create) || !self.armed(key, at) {
            return Step::Ignored;
        }
        self.edit(|name| push_name(name, text))
    }

    /// Changes the text of a step that has one.
    fn edit(&mut self, change: impl FnOnce(&mut String)) -> Step {
        match self.stage {
            Stage::Create => change(&mut self.create.name),
            Stage::Delete => change(&mut self.typed),
            _ => return Step::Ignored,
        }
        self.note = None;
        self.refresh(None);
        Step::Redraw
    }

    /// One step back; closes where there is none.
    fn back(&mut self) -> Step {
        let stage = match &self.stage {
            Stage::Loading(Read::Project { .. }) | Stage::Unread(Read::Project { .. }, _)
                if self.list.current =>
            {
                Stage::List
            }
            Stage::Loading(Read::List { cursor: Some(_) })
            | Stage::Unread(Read::List { cursor: Some(_) }, _) => Stage::List,
            Stage::Loading(_)
            | Stage::Unread(..)
            | Stage::List
            | Stage::Sending
            | Stage::Result { .. } => return Step::Close,
            Stage::Detail | Stage::Create => return self.open_list(),
            Stage::Settings | Stage::Relink | Stage::Delete => {
                self.settings = None;
                self.typed.clear();
                self.delete_chats = false;
                Stage::Detail
            }
            Stage::Preview => match self.change.take() {
                Some(Change::Create(_)) => Stage::Create,
                Some(Change::Update(_)) => Stage::Settings,
                Some(Change::Relink(_)) => Stage::Relink,
                Some(Change::Delete(_)) => Stage::Delete,
                None => return Step::Close,
            },
            // The confirmation of the host is dropped with its question.
            Stage::Confirm(_) => Stage::Preview,
        };
        self.enter(stage)
    }

    fn open_list(&mut self) -> Step {
        if self.list.current {
            self.enter(Stage::List)
        } else {
            self.start(Read::List { cursor: None })
        }
    }

    fn start(&mut self, read: Read) -> Step {
        // The assistant shows its list itself.
        if self.assistant.is_some() && matches!(read, Read::List { .. }) {
            return Step::Close;
        }
        self.enter(Stage::Loading(read.clone()));
        Step::Read(read)
    }

    fn choose(&mut self, pick: Pick) -> Step {
        match pick {
            Pick::Close => Step::Close,
            Pick::Back => self.back(),
            Pick::Again => {
                let read = match &self.stage {
                    Stage::Unread(read, _) => read.clone(),
                    Stage::Result { again, .. } => again.clone(),
                    _ => match &self.detail {
                        Some(detail) => Read::Project {
                            key: detail.view.project_key.clone(),
                        },
                        None => Read::List { cursor: None },
                    },
                };
                self.start(read)
            }
            Pick::New => {
                self.create = CreateDraft::default();
                self.enter(Stage::Create)
            }
            Pick::Form => self.enter(Stage::Create),
            Pick::Project(index) => match self.list.rows.get(index) {
                Some(row) => {
                    let key = row.key.clone();
                    self.start(Read::Project { key })
                }
                None => Step::Ignored,
            },
            Pick::More => match self.list.next.clone() {
                Some(cursor) => self.start(Read::List {
                    cursor: Some(cursor),
                }),
                None => Step::Ignored,
            },
            Pick::Settings => match &self.detail {
                Some(detail) => {
                    self.settings = Some(SettingsDraft::of(&detail.view));
                    self.enter(Stage::Settings)
                }
                None => Step::Ignored,
            },
            Pick::Relink => self.enter(Stage::Relink),
            Pick::Delete => {
                self.typed.clear();
                self.delete_chats = false;
                self.enter(Stage::Delete)
            }
            Pick::Memory(_)
            | Pick::ReadGeneral
            | Pick::UnknownOrigin
            | Pick::ReadProjects
            | Pick::Released
            | Pick::Source(_)
            | Pick::DeleteChats => self.toggle(pick),
            Pick::Decide(decision) => self.preview_relink(decision),
            Pick::Continue => match self.stage {
                Stage::Create => self.preview_create(),
                Stage::Settings => self.preview_settings(),
                Stage::Delete => self.preview_delete(),
                _ => Step::Ignored,
            },
            Pick::Send => self.send(),
            Pick::OpenChat => match &self.stage {
                Stage::Result {
                    outcome:
                        Outcome::Created {
                            key,
                            session,
                            project,
                            ..
                        },
                    ..
                } => Step::OpenChat {
                    key: key.clone(),
                    session: session.clone(),
                    project: project.clone(),
                },
                _ => Step::Ignored,
            },
        }
    }

    fn toggle(&mut self, pick: Pick) -> Step {
        self.note = None;
        match self.stage {
            Stage::Create => self.create.toggle(pick),
            Stage::Delete if pick == Pick::DeleteChats => self.delete_chats = !self.delete_chats,
            Stage::Settings => {
                let (Some(draft), Some(detail)) = (&mut self.settings, &self.detail) else {
                    return Step::Ignored;
                };
                match pick {
                    Pick::ReadGeneral => {
                        draft.read_general = !draft.read_general;
                        draft.include_unknown_origin &= draft.read_general;
                    }
                    Pick::UnknownOrigin => {
                        draft.include_unknown_origin =
                            draft.read_general && !draft.include_unknown_origin;
                    }
                    Pick::ReadProjects => draft.read_projects = !draft.read_projects,
                    Pick::Released => draft.released = !draft.released,
                    Pick::Source(index) => {
                        if let Some(row) = detail.source_rows().get(index)
                            && !draft.toggle(&row.choice)
                        {
                            self.note = Some(Note::SourceLimit);
                        }
                    }
                    _ => {}
                }
            }
            _ => return Step::Ignored,
        }
        self.refresh(Some(pick));
        Step::Redraw
    }

    // -- changes ---------------------------------------------------------

    fn preview_create(&mut self) -> Step {
        let draft = &self.create;
        let change = Change::Create(ProjectCreateParams {
            // One per preview: the confirmed request repeats it unchanged.
            request_id: SessionId::new().as_str().to_owned(),
            name: draft.name.trim().to_owned(),
            memory: draft.memory(),
            read_general: draft.isolated && draft.read_general,
            read_projects: draft.isolated && draft.read_projects,
            released: draft.isolated && draft.released,
            instance_id: self.assistant.clone(),
            confirmation: None,
        });
        // Only the name can be wrong here.
        self.preview(change, Note::NameInvalid)
    }

    fn preview_settings(&mut self) -> Step {
        let (Some(draft), Some(detail)) = (&self.settings, &self.detail) else {
            return Step::Ignored;
        };
        match draft.params(&detail.view, self.assistant.as_ref()) {
            Some(params) => self.preview(Change::Update(params), Note::Invalid),
            None => self.remark(Note::NothingToChange),
        }
    }

    fn preview_relink(&mut self, decision: ProjectFolderDecision) -> Step {
        let Some(view) = self.detail.as_ref().map(|detail| &detail.view) else {
            return Step::Ignored;
        };
        let Some(project_id) = view.project_id.clone() else {
            return Step::Ignored;
        };
        let change = Change::Relink(ProjectMemoryRelinkParams {
            project_key: view.project_key.clone(),
            project_id,
            expected_revision: view.revision,
            decision,
            confirmation: None,
        });
        self.preview(change, Note::Invalid)
    }

    fn preview_delete(&mut self) -> Step {
        let Some(view) = self.detail.as_ref().map(|detail| &detail.view) else {
            return Step::Ignored;
        };
        let (Some(project_id), Some(part_id)) = (view.project_id.clone(), view.part_id.clone())
        else {
            return Step::Ignored;
        };
        if self.typed != view.label {
            return Step::Ignored;
        }
        let change = Change::Delete(ProjectMemoryDeleteParams {
            target: target(view, self.assistant.as_ref()),
            project_id,
            part_id,
            expected_revision: view.revision,
            name: self.typed.clone(),
            delete_chats: self.delete_chats,
            confirmation: None,
        });
        self.preview(change, Note::Invalid)
    }

    fn preview(&mut self, change: Change, refused: Note) -> Step {
        if change.validate().is_err() {
            return self.remark(refused);
        }
        self.effect = self.effect_of(&change);
        self.change = Some(change);
        self.enter(Stage::Preview)
    }

    /// The explicit choice in a preview or a confirmation. The change leaves
    /// the dialog, so it cannot be sent a second time.
    fn send(&mut self) -> Step {
        if self.tick(jiff::Timestamp::now()) {
            return Step::Redraw;
        }
        let confirmation = match &self.stage {
            Stage::Preview => None,
            Stage::Confirm(challenge) => Some(challenge.confirmation.clone()),
            _ => return Step::Ignored,
        };
        let Some(change) = self.change.take() else {
            return Step::Ignored;
        };
        let change = match confirmation {
            Some(confirmation) => change.confirmed(confirmation),
            None => change,
        };
        self.again = Some(change.afterwards());
        self.enter(Stage::Sending);
        Step::Send(change)
    }
}

impl CreateDraft {
    fn memory(&self) -> ProjectMemoryChoice {
        if self.isolated {
            ProjectMemoryChoice::Isolated
        } else {
            ProjectMemoryChoice::Normal
        }
    }

    fn toggle(&mut self, pick: Pick) {
        match pick {
            Pick::Memory(ProjectMemoryChoice::Isolated) => self.isolated = true,
            // The switches belong to an isolated memory only.
            Pick::Memory(ProjectMemoryChoice::Normal) => {
                *self = Self {
                    name: std::mem::take(&mut self.name),
                    ..Self::default()
                };
            }
            Pick::ReadGeneral if self.isolated => self.read_general = !self.read_general,
            Pick::ReadProjects if self.isolated => self.read_projects = !self.read_projects,
            Pick::Released if self.isolated => self.released = !self.released,
            _ => {}
        }
    }
}

impl List {
    /// Adds one page and returns the option of its first new project.
    fn add(&mut self, page: ProjectsResult, cursor: Option<&str>) -> usize {
        if cursor.is_none() {
            *self = Self::default();
        }
        // "New project" comes first.
        let first = if cursor.is_none() {
            0
        } else {
            self.rows.len() + 1
        };
        self.current = true;
        for project in page.projects {
            if project.project_key == NO_PROJECT_KEY
                || self.rows.iter().any(|row| row.key == project.project_key)
            {
                continue;
            }
            if self.rows.len() >= MAX_ROWS {
                self.full = true;
                break;
            }
            self.rows.push(Row {
                key: project.project_key,
                label: project.label,
                path_hint: project.path_hint,
                memory: project.memory,
            });
        }
        // A cursor that does not move would never end.
        self.next = page
            .next_cursor
            .filter(|next| !self.full && Some(next.as_str()) != cursor);
        first
    }
}

/// Adds text to a name, without control characters and within the limit.
fn push_name(name: &mut String, text: &str) {
    for letter in text.chars().filter(|letter| !letter.is_control()) {
        if name.len() + letter.len_utf8() > MAX_NAME_BYTES {
            break;
        }
        name.push(letter);
    }
}
