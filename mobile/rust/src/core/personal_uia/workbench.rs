//! Optional, explicit owner-shared notes and schedules. A one-use native
//! review pins the grant, sharing policy and selected row. The UI can never
//! supply the expected revision or substitute a different object for an edit.
//!
//! Full notes use the second notes version. Each edit is first previewed by
//! the host, and only the exact previewed change can be applied. An older
//! server answers the first list with the first version instead.
//!
//! Runs of a schedule belong to the automation release with its own sharing
//! revision. A page of schedules only names the schedule whose runs are read.
use std::sync::Arc;

use super::{
    MobileEvidenceState, MobilePersonalUiaSettingsStatus as Status, MobilePersonalUiaVisit,
};

#[cfg(feature = "onion")]
use {
    super::PersonalUiaReader,
    harw_protocol::uia::{
        AssistantAutomationAction as RunsAction, AssistantAutomationKind, AssistantAutomationReply,
        AssistantAutomationRequest, AssistantAutomationResult as RunsOutcome,
        AssistantAutomationStatus, AssistantChecklistItem, AssistantEvidenceState,
        AssistantLinkedSchedule, AssistantNoteAuthor, AssistantNoteContent, AssistantNoteLink,
        AssistantNoteLinkKind, AssistantNoteLinkState, AssistantNoteRelation,
        AssistantNoteRelationKind, AssistantNoteRow, AssistantNotebook2Action as NotebookAction,
        AssistantNotebook2Change, AssistantNotebook2Edit as Edit, AssistantNotebook2Reply,
        AssistantNotebook2Request, AssistantNotebook2Result as NotebookOutcome,
        AssistantNotebook2Row, AssistantPermissionsRequest, AssistantResearchReport,
        AssistantRunChange, AssistantRunGap, AssistantRunOutcome, AssistantRunRow,
        AssistantScheduleChoice, AssistantScheduleKind, AssistantScheduleRow,
        AssistantScheduleStatus, AssistantWorkbenchAction as Action, AssistantWorkbenchReply,
        AssistantWorkbenchRequest, AssistantWorkbenchResult as Outcome,
    },
    harw_types::WorkId,
    std::{
        num::NonZeroU64,
        sync::{Mutex, Weak},
        time::{Duration, Instant},
    },
};

/// `FullNotes` falls back to the first notes version on an older server. The
/// commands from `NewNote` to `ChooseSchedules` only request a preview.
/// `ApplyChange` is the only write among the full note commands.
#[derive(uniffi::Enum)]
pub enum MobilePersonalUiaWorkbenchCommand {
    Notes {
        query: String,
        archived: bool,
    },
    Scheduled,
    Next,
    Open {
        index: u32,
    },
    Create {
        id: String,
        text: String,
    },
    Save {
        text: String,
    },
    Delete,
    FullNotes {
        query: String,
        archived: bool,
    },
    NewNote {
        id: String,
        content: MobilePersonalUiaNoteContent,
    },
    EditNote {
        content: MobilePersonalUiaNoteContent,
    },
    CheckItem {
        index: u32,
        done: bool,
    },
    PinNote {
        pinned: bool,
    },
    ArchiveNote {
        archived: bool,
    },
    DeleteNote,
    ChooseSchedules {
        choice: MobilePersonalUiaNoteScheduleChoice,
    },
    ApplyChange,
    /// Which notes and topics are linked with the open full note. The note
    /// stays open.
    Related,
    /// Completed runs of one schedule. `Open` on a page of schedules reads the
    /// same.
    Runs {
        schedule: String,
    },
    /// Keep the shown result of one run as a note.
    SaveRun {
        index: u32,
    },
}

#[derive(uniffi::Enum)]
pub enum MobilePersonalUiaWorkbenchResult {
    Notes {
        rows: Vec<MobilePersonalUiaNote>,
        more: bool,
    },
    Note {
        note: MobilePersonalUiaNote,
        text: String,
    },
    Saved {
        id: String,
        revision: u64,
        current_revision: u64,
        replay: bool,
        deleted: bool,
    },
    Conflict {
        id: String,
        current_revision: Option<u64>,
    },
    Protected {
        id: String,
    },
    Scheduled {
        rows: Vec<MobilePersonalUiaSchedule>,
        more: bool,
    },
    FullNotes {
        rows: Vec<MobilePersonalUiaFullNote>,
        more: bool,
    },
    FullNote {
        note: MobilePersonalUiaFullNote,
        content: MobilePersonalUiaNoteContent,
        schedules: Vec<MobilePersonalUiaNoteSchedule>,
        links: Vec<MobilePersonalUiaNoteLink>,
    },
    /// Answers `Related`. The review still belongs to the open full note.
    Related {
        id: String,
        /// False if the references could not be read, for example because
        /// this server does not offer them. The rows are then empty.
        available: bool,
        rows: Vec<MobilePersonalUiaNoteRelation>,
        /// Links of this note to deleted notes.
        removed: u16,
        more: bool,
    },
    /// The host accepted this preview and nothing was changed yet. Revision
    /// zero is a new note. The schedules are those to which the choice applies.
    ChangeReview {
        id: String,
        revision: u64,
        change: MobilePersonalUiaNoteChange,
        choice: Option<MobilePersonalUiaNoteScheduleChoice>,
        schedules: Vec<MobilePersonalUiaNoteSchedule>,
    },
    /// Nothing was changed. The owner must first decide about these schedules.
    ScheduleChoice {
        id: String,
        revision: u64,
        change: MobilePersonalUiaNoteChange,
        schedules: Vec<MobilePersonalUiaNoteSchedule>,
    },
    Runs {
        schedule: String,
        rows: Vec<MobilePersonalUiaRun>,
        more: bool,
    },
    RunSaved {
        schedule: String,
        note: String,
        revision: u64,
        replay: bool,
    },
    /// Nothing was saved.
    RunRefused {
        schedule: String,
    },
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaRun {
    pub work: String,
    pub due_at: String,
    pub completed_at: String,
    pub outcome: MobilePersonalUiaRunOutcome,
    /// None if there is no evaluated report for this run.
    pub report: Option<MobilePersonalUiaRunReport>,
    pub saved_note: Option<String>,
    /// The result still counts, has no note yet and may become one.
    pub can_save: bool,
}

/// What was not checked is never an unchanged page.
#[derive(uniffi::Enum)]
pub enum MobilePersonalUiaRunOutcome {
    Delivered,
    Measured {
        url: String,
        observed_at: String,
        change: MobilePersonalUiaRunChange,
        /// None if there was no earlier run.
        compared_with: Option<String>,
        digest: String,
        evidence: MobileEvidenceState,
        /// Unverified text of the page.
        excerpt: Option<String>,
    },
    Checked {
        observed_at: String,
        change: MobilePersonalUiaRunChange,
    },
    Unavailable {
        gap: MobilePersonalUiaRunGap,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaRunChange {
    /// First reading, nothing to compare.
    Baseline,
    NoMatch,
    Unchanged,
    Appeared,
    Removed,
    Changed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaRunGap {
    Refused,
    Redirect,
    Gone,
    Unreachable,
    Timeout,
    Unsupported,
    TooLarge,
    Stale,
    Untrusted,
    Interrupted,
    BudgetExhausted,
    PendingDomain,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaRunReport {
    pub partial: bool,
    pub findings: Vec<String>,
    pub gaps: Vec<MobilePersonalUiaRunGap>,
    pub next_step: Option<String>,
}

#[derive(Clone, uniffi::Record)]
pub struct MobilePersonalUiaChecklistItem {
    pub text: String,
    pub done: bool,
}

#[derive(Clone, uniffi::Record)]
pub struct MobilePersonalUiaNoteContent {
    pub title: Option<String>,
    pub text: String,
    pub tags: Vec<String>,
    pub checklist: Vec<MobilePersonalUiaChecklistItem>,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaFullNote {
    pub id: String,
    pub revision: u64,
    pub title: Option<String>,
    pub excerpt: String,
    pub tags: Vec<String>,
    pub checklist_total: u16,
    pub checklist_done: u16,
    pub assistant_authored: bool,
    pub updated_at: String,
    pub archived: bool,
    pub pinned: bool,
    /// Decided by the host alone.
    pub editable: bool,
    /// Active schedules that use this note.
    pub schedules: u16,
    /// Most severe link state. None if the host reported no links.
    #[uniffi(default = None)]
    pub link_state: Option<MobilePersonalUiaNoteLinkState>,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaNoteLinkKind {
    Memory,
    Job,
    Goal,
    Task,
    Evidence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaNoteLinkState {
    Current,
    NeedsReview,
    Withdrawn,
    /// Not visible or not checked now. This never means that it is gone.
    NotVisible,
}

/// The target itself stays on the host.
#[derive(Clone, uniffi::Record)]
pub struct MobilePersonalUiaNoteLink {
    pub kind: MobilePersonalUiaNoteLinkKind,
    pub revision: Option<u64>,
    pub current_revision: Option<u64>,
    pub state: MobilePersonalUiaNoteLinkState,
}

/// Another note or a research topic. A topic only ever points here.
#[derive(Clone, uniffi::Record)]
pub struct MobilePersonalUiaNoteRelation {
    pub topic: bool,
    pub id: String,
    pub incoming: bool,
    pub state: MobilePersonalUiaNoteLinkState,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaNoteScheduleChoice {
    /// Stop the listed schedules with the change.
    Cancel,
    /// Keep them on the note revision that was already reviewed.
    Detach,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaNoteScheduleKind {
    Reminder,
    Research,
    SetupHealth,
    PersonaAnniversary,
    Briefing,
    Reflect,
    GoalRevisit,
    Survey,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaNoteScheduleStatus {
    Scheduled,
    Paused,
    Cancelled,
    Finished,
    Expired,
    SourceChanged,
    SourceForgotten,
    Revoked,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaNoteSchedule {
    pub id: String,
    pub revision: u64,
    pub kind: MobilePersonalUiaNoteScheduleKind,
    pub status: MobilePersonalUiaNoteScheduleStatus,
    /// None if the host knows no next time.
    pub next_due: Option<String>,
    pub busy: bool,
}

#[derive(uniffi::Enum)]
pub enum MobilePersonalUiaNoteChange {
    Create {
        content: MobilePersonalUiaNoteContent,
    },
    Save {
        content: MobilePersonalUiaNoteContent,
    },
    Check {
        item: String,
        done: bool,
    },
    Archive {
        archived: bool,
    },
    Pin {
        pinned: bool,
    },
    Delete,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaNote {
    pub id: String,
    pub revision: u64,
    pub title: Option<String>,
    pub excerpt: String,
    pub assistant_authored: bool,
    pub updated_at: String,
    pub archived: bool,
    pub pinned: bool,
    pub read_only: bool,
}

#[derive(uniffi::Enum)]
pub enum MobilePersonalUiaScheduleKind {
    Reminder,
    Research,
    SetupHealth,
    PersonaAnniversary,
}

#[derive(uniffi::Enum)]
pub enum MobilePersonalUiaScheduleStatus {
    Scheduled,
    Paused,
    Cancelled,
    Finished,
    Expired,
    SourceChanged,
    Revoked,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaSchedule {
    pub id: String,
    pub revision: u64,
    pub kind: MobilePersonalUiaScheduleKind,
    pub status: MobilePersonalUiaScheduleStatus,
    pub next_due: Option<String>,
    pub expires_at: String,
    pub time_zone: String,
    pub runs: u16,
    pub last_run_at: Option<String>,
    pub last_change: Option<bool>,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaWorkbench {
    pub status: Status,
    pub valid_for_millis: u64,
    pub grant_revision: Option<u64>,
    pub sharing_revision: Option<u64>,
    pub expires_at: Option<String>,
    pub writable: bool,
    pub result: Option<MobilePersonalUiaWorkbenchResult>,
    pub review: Option<Arc<MobilePersonalUiaWorkbenchReview>>,
}

#[derive(uniffi::Object)]
pub struct MobilePersonalUiaWorkbenchReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    saved: Mutex<Option<Binding>>,
}

#[cfg(feature = "onion")]
struct Binding {
    grant: NonZeroU64,
    sharing: NonZeroU64,
    valid_until: Instant,
    expires_at: jiff::Timestamp,
    writable: bool,
    page: Page,
}

#[cfg(feature = "onion")]
enum Page {
    Notes {
        query: String,
        archived: bool,
        ids: Vec<String>,
        next: Option<u16>,
    },
    Note {
        id: String,
        revision: u64,
        protected: bool,
    },
    Scheduled {
        schedules: Vec<String>,
        next: Option<u16>,
    },
    /// The sharing revision of this page belongs to the automation release.
    Runs {
        schedule: String,
        /// None for a row that cannot become a note.
        runs: Vec<Option<WorkId>>,
        next: Option<WorkId>,
    },
    FullNotes {
        query: String,
        archived: bool,
        ids: Vec<String>,
        next: Option<u16>,
    },
    FullNote {
        id: String,
        revision: u64,
        editable: bool,
        /// Checklist texts in order.
        items: Vec<String>,
    },
    /// Refused until the owner decides about linked schedules.
    Choice(Pending),
    /// Accepted by the host and ready to be applied unchanged.
    Change {
        pending: Pending,
        review: String,
        review_until: jiff::Timestamp,
    },
}

#[cfg(feature = "onion")]
impl Page {
    fn full(&self) -> bool {
        matches!(
            self,
            Self::FullNotes { .. } | Self::FullNote { .. } | Self::Choice(_) | Self::Change { .. }
        )
    }
}

/// The exact change sent to the host, with the text of a checked item for
/// display. The wire names that item only by its index.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Pending {
    change: AssistantNotebook2Change,
    item: Option<String>,
}

#[cfg(feature = "onion")]
impl Pending {
    fn view(&self) -> Result<MobilePersonalUiaNoteChange, Status> {
        use MobilePersonalUiaNoteChange as View;
        Ok(match &self.change.edit {
            Edit::Save { content } if self.change.expected == 0 => View::Create {
                content: content.clone().into(),
            },
            Edit::Save { content } => View::Save {
                content: content.clone().into(),
            },
            Edit::Check { done, .. } => View::Check {
                item: self.item.clone().ok_or(Status::Unavailable)?,
                done: *done,
            },
            Edit::Archive { archived } => View::Archive {
                archived: *archived,
            },
            Edit::Pin { pinned } => View::Pin { pinned: *pinned },
            Edit::Delete {} => View::Delete,
            Edit::Link { .. } | Edit::Unlink { .. } | Edit::Remember { .. } | Edit::Task { .. } => {
                return Err(Status::Unavailable);
            }
        })
    }

    fn preview(self) -> (NotebookAction, Option<String>) {
        let Self { change, item } = self;
        (NotebookAction::Preview { change }, item)
    }
}

/// An unknown feature is refused as `Denied` by an older host and as
/// `Unsupported` after a partial negotiation. Nothing else proves an older
/// server, a network fault in particular does not.
#[cfg(feature = "onion")]
fn older_server(status: Status) -> bool {
    matches!(status, Status::Denied | Status::Unsupported)
}

#[cfg(feature = "onion")]
impl Binding {
    /// The next request on a full notes page, with the text of a checked item.
    fn notebook_action(
        &self,
        command: MobilePersonalUiaWorkbenchCommand,
        now: Instant,
    ) -> Result<(NotebookAction, Option<String>), Status> {
        use MobilePersonalUiaWorkbenchCommand as Command;
        if now >= self.valid_until {
            return Err(Status::RefreshRequired);
        }
        let edit = |id: &str, expected: u64, edit: Edit| Pending {
            change: AssistantNotebook2Change {
                id: id.to_owned(),
                expected,
                edit,
                schedules: None,
            },
            item: None,
        };
        match (&self.page, command) {
            (
                Page::FullNotes {
                    query,
                    archived,
                    next: Some(offset),
                    ..
                },
                Command::Next,
            ) => Ok((
                NotebookAction::List {
                    query: query.clone(),
                    archived: *archived,
                    offset: *offset,
                },
                None,
            )),
            (Page::FullNotes { ids, .. }, Command::Open { index }) => {
                let index = usize::try_from(index).map_err(|_| Status::RefreshRequired)?;
                let id = ids.get(index).ok_or(Status::RefreshRequired)?.clone();
                Ok((NotebookAction::Get { id }, None))
            }
            (Page::FullNotes { .. }, Command::NewNote { id, content }) if self.writable => {
                let content = content.into();
                Ok(edit(&id, 0, Edit::Save { content }).preview())
            }
            (
                Page::FullNote {
                    id,
                    revision,
                    editable: true,
                    ..
                },
                Command::EditNote { content },
            ) if self.writable => {
                let content = content.into();
                Ok(edit(id, *revision, Edit::Save { content }).preview())
            }
            (
                Page::FullNote {
                    id,
                    revision,
                    editable: true,
                    items,
                },
                Command::CheckItem { index, done },
            ) if self.writable => {
                let position = usize::try_from(index).map_err(|_| Status::RefreshRequired)?;
                let item = items.get(position).ok_or(Status::RefreshRequired)?.clone();
                let index = u16::try_from(index).map_err(|_| Status::RefreshRequired)?;
                let mut pending = edit(id, *revision, Edit::Check { index, done });
                pending.item = Some(item);
                Ok(pending.preview())
            }
            (
                Page::FullNote {
                    id,
                    revision,
                    editable: true,
                    ..
                },
                Command::PinNote { pinned },
            ) if self.writable => Ok(edit(id, *revision, Edit::Pin { pinned }).preview()),
            (
                Page::FullNote {
                    id,
                    revision,
                    editable: true,
                    ..
                },
                Command::ArchiveNote { archived },
            ) if self.writable => Ok(edit(id, *revision, Edit::Archive { archived }).preview()),
            (
                Page::FullNote {
                    id,
                    revision,
                    editable: true,
                    ..
                },
                Command::DeleteNote,
            ) if self.writable => Ok(edit(id, *revision, Edit::Delete {}).preview()),
            (Page::Choice(pending), Command::ChooseSchedules { choice }) if self.writable => {
                let mut pending = pending.clone();
                pending.change.schedules = Some(choice.into());
                Ok(pending.preview())
            }
            // New content may affect the schedules differently, so an earlier
            // choice does not carry over.
            (
                Page::Choice(pending) | Page::Change { pending, .. },
                Command::EditNote { content },
            ) if self.writable && matches!(pending.change.edit, Edit::Save { .. }) => {
                let content = content.into();
                let AssistantNotebook2Change { id, expected, .. } = &pending.change;
                Ok(edit(id, *expected, Edit::Save { content }).preview())
            }
            (
                Page::Change {
                    pending,
                    review,
                    review_until,
                },
                Command::ApplyChange,
            ) if self.writable => Ok((
                NotebookAction::Apply {
                    change: pending.change.clone(),
                    review: review.clone(),
                    review_until: *review_until,
                },
                pending.item.clone(),
            )),
            (
                _,
                Command::NewNote { .. }
                | Command::EditNote { .. }
                | Command::CheckItem { .. }
                | Command::PinNote { .. }
                | Command::ArchiveNote { .. }
                | Command::DeleteNote
                | Command::ChooseSchedules { .. }
                | Command::ApplyChange
                | Command::SaveRun { .. }
                | Command::Create { .. }
                | Command::Save { .. }
                | Command::Delete,
            ) => Err(Status::Denied),
            _ => Err(Status::RefreshRequired),
        }
    }

    fn action(
        &self,
        command: MobilePersonalUiaWorkbenchCommand,
        now: Instant,
    ) -> Result<Action, Status> {
        use MobilePersonalUiaWorkbenchCommand as Command;
        if now >= self.valid_until {
            return Err(Status::RefreshRequired);
        }
        match (&self.page, command) {
            (
                Page::Notes {
                    query,
                    archived,
                    next: Some(offset),
                    ..
                },
                Command::Next,
            ) => Ok(Action::List {
                query: query.clone(),
                archived: *archived,
                offset: *offset,
            }),
            (
                Page::Scheduled {
                    next: Some(offset), ..
                },
                Command::Next,
            ) => Ok(Action::Scheduled { offset: *offset }),
            (Page::Notes { ids, .. }, Command::Open { index }) => {
                let index = usize::try_from(index).map_err(|_| Status::RefreshRequired)?;
                Ok(Action::Get {
                    id: ids.get(index).ok_or(Status::RefreshRequired)?.clone(),
                })
            }
            (Page::Notes { .. }, Command::Create { id, text }) if self.writable => {
                Ok(Action::Save {
                    id,
                    expected: 0,
                    text,
                })
            }
            (
                Page::Note {
                    id,
                    revision,
                    protected: false,
                },
                Command::Save { text },
            ) if self.writable => Ok(Action::Save {
                id: id.clone(),
                expected: *revision,
                text,
            }),
            (
                Page::Note {
                    id,
                    revision,
                    protected: false,
                },
                Command::Delete,
            ) if self.writable => Ok(Action::Delete {
                id: id.clone(),
                expected: *revision,
            }),
            (
                _,
                Command::Create { .. }
                | Command::Save { .. }
                | Command::Delete
                | Command::SaveRun { .. },
            ) => Err(Status::Denied),
            _ => Err(Status::RefreshRequired),
        }
    }

    /// The next request about runs, or None for a step of the notebook itself.
    /// It names a sharing revision only if this page already has the one of
    /// the automation release.
    fn runs_action(
        &self,
        command: &MobilePersonalUiaWorkbenchCommand,
        now: Instant,
    ) -> Result<Option<(Option<NonZeroU64>, RunsAction)>, Status> {
        use MobilePersonalUiaWorkbenchCommand as Command;
        if now >= self.valid_until {
            return Err(Status::RefreshRequired);
        }
        match (&self.page, command) {
            (Page::Scheduled { schedules, .. }, Command::Open { index }) => {
                let index = usize::try_from(*index).map_err(|_| Status::RefreshRequired)?;
                let schedule = schedules.get(index).ok_or(Status::RefreshRequired)?.clone();
                Ok(Some((
                    None,
                    RunsAction::Runs {
                        schedule,
                        after: None,
                    },
                )))
            }
            (
                Page::Runs {
                    schedule,
                    next: Some(after),
                    ..
                },
                Command::Next,
            ) => Ok(Some((
                Some(self.sharing),
                RunsAction::Runs {
                    schedule: schedule.clone(),
                    after: Some(after.clone()),
                },
            ))),
            (Page::Runs { schedule, runs, .. }, Command::SaveRun { index }) if self.writable => {
                let index = usize::try_from(*index).map_err(|_| Status::RefreshRequired)?;
                let run = runs.get(index).ok_or(Status::RefreshRequired)?;
                Ok(Some((
                    Some(self.sharing),
                    RunsAction::SaveResult {
                        schedule: schedule.clone(),
                        run: run.clone().ok_or(Status::Denied)?,
                    },
                )))
            }
            _ => Ok(None),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantRunChange> for MobilePersonalUiaRunChange {
    fn from(change: AssistantRunChange) -> Self {
        use AssistantRunChange as Change;
        match change {
            Change::Baseline => Self::Baseline,
            Change::NoMatch => Self::NoMatch,
            Change::Unchanged => Self::Unchanged,
            Change::Appeared => Self::Appeared,
            Change::Removed => Self::Removed,
            Change::Changed => Self::Changed,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantRunGap> for MobilePersonalUiaRunGap {
    fn from(gap: AssistantRunGap) -> Self {
        use AssistantRunGap as Gap;
        match gap {
            Gap::Refused => Self::Refused,
            Gap::Redirect => Self::Redirect,
            Gap::Gone => Self::Gone,
            Gap::Unreachable => Self::Unreachable,
            Gap::Timeout => Self::Timeout,
            Gap::Unsupported => Self::Unsupported,
            Gap::TooLarge => Self::TooLarge,
            Gap::Stale => Self::Stale,
            Gap::Untrusted => Self::Untrusted,
            Gap::Interrupted => Self::Interrupted,
            Gap::BudgetExhausted => Self::BudgetExhausted,
            Gap::PendingDomain => Self::PendingDomain,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantRunOutcome> for MobilePersonalUiaRunOutcome {
    fn from(outcome: AssistantRunOutcome) -> Self {
        use AssistantRunOutcome as Outcome;
        match outcome {
            Outcome::Delivered {} => Self::Delivered,
            Outcome::Measured {
                url,
                observed_at,
                change,
                compared_with,
                digest,
                evidence,
                excerpt,
            } => Self::Measured {
                url,
                observed_at: observed_at.to_string(),
                change: change.into(),
                compared_with: compared_with.map(|run| run.as_str().to_owned()),
                digest: digest.to_string(),
                evidence: evidence.into(),
                excerpt,
            },
            Outcome::Checked {
                observed_at,
                change,
            } => Self::Checked {
                observed_at: observed_at.to_string(),
                change: change.into(),
            },
            Outcome::Unavailable { gap } => Self::Unavailable { gap: gap.into() },
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantResearchReport> for MobilePersonalUiaRunReport {
    fn from(report: AssistantResearchReport) -> Self {
        Self {
            partial: report.partial,
            findings: report.findings.into_iter().map(|row| row.text).collect(),
            gaps: report.gaps.into_iter().map(Into::into).collect(),
            next_step: report.next_step,
        }
    }
}

/// The run that this row can still keep as a note.
#[cfg(feature = "onion")]
fn saveable(row: &AssistantRunRow, writable: bool) -> Option<WorkId> {
    let available = matches!(
        row.outcome,
        AssistantRunOutcome::Measured {
            evidence: AssistantEvidenceState::Available,
            ..
        }
    );
    (writable && available && row.saved_note.is_none()).then(|| row.work.clone())
}

#[cfg(feature = "onion")]
impl From<(AssistantRunRow, bool)> for MobilePersonalUiaRun {
    fn from((row, can_save): (AssistantRunRow, bool)) -> Self {
        Self {
            work: row.work.as_str().to_owned(),
            due_at: row.due_at.to_string(),
            completed_at: row.completed_at.to_string(),
            outcome: row.outcome.into(),
            report: row.report.map(Into::into),
            saved_note: row.saved_note,
            can_save,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantNoteRow> for MobilePersonalUiaNote {
    fn from(row: AssistantNoteRow) -> Self {
        let assistant_authored = matches!(row.author, AssistantNoteAuthor::Assistant);
        Self {
            id: row.id,
            revision: row.revision,
            title: row.title,
            excerpt: row.excerpt,
            assistant_authored,
            updated_at: row.updated_at.to_string(),
            archived: row.archived,
            pinned: row.pinned,
            read_only: row.protected || assistant_authored || row.archived,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantScheduleRow> for MobilePersonalUiaSchedule {
    fn from(row: AssistantScheduleRow) -> Self {
        use AssistantScheduleKind as Kind;
        use AssistantScheduleStatus as State;
        use MobilePersonalUiaScheduleKind as MobileKind;
        use MobilePersonalUiaScheduleStatus as MobileState;
        Self {
            id: row.id,
            revision: row.revision,
            kind: match row.kind {
                Kind::Reminder => MobileKind::Reminder,
                Kind::Research => MobileKind::Research,
                Kind::SetupHealth => MobileKind::SetupHealth,
                Kind::PersonaAnniversary => MobileKind::PersonaAnniversary,
            },
            status: match row.status {
                State::Scheduled => MobileState::Scheduled,
                State::Paused => MobileState::Paused,
                State::Cancelled => MobileState::Cancelled,
                State::Finished => MobileState::Finished,
                State::Expired => MobileState::Expired,
                State::SourceChanged => MobileState::SourceChanged,
                State::Revoked => MobileState::Revoked,
            },
            next_due: row.next_due.map(|time| time.to_string()),
            expires_at: row.expires_at.to_string(),
            time_zone: row.time_zone,
            runs: row.runs,
            last_run_at: row.last_run_at.map(|time| time.to_string()),
            last_change: row.last_change,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantNoteContent> for MobilePersonalUiaNoteContent {
    fn from(content: AssistantNoteContent) -> Self {
        Self {
            title: content.title,
            text: content.text,
            tags: content.tags,
            checklist: content
                .checklist
                .into_iter()
                .map(|item| MobilePersonalUiaChecklistItem {
                    text: item.text,
                    done: item.done,
                })
                .collect(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobilePersonalUiaNoteContent> for AssistantNoteContent {
    fn from(content: MobilePersonalUiaNoteContent) -> Self {
        Self {
            title: content.title,
            text: content.text,
            tags: content.tags,
            checklist: content
                .checklist
                .into_iter()
                .map(|item| AssistantChecklistItem {
                    text: item.text,
                    done: item.done,
                })
                .collect(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantNotebook2Row> for MobilePersonalUiaFullNote {
    fn from(row: AssistantNotebook2Row) -> Self {
        Self {
            id: row.id,
            revision: row.revision,
            title: row.title,
            excerpt: row.excerpt,
            tags: row.tags,
            checklist_total: row.checklist_total,
            checklist_done: row.checklist_done,
            assistant_authored: matches!(row.author, AssistantNoteAuthor::Assistant),
            updated_at: row.updated_at.to_string(),
            archived: row.archived,
            pinned: row.pinned,
            editable: row.editable,
            schedules: row.schedules,
            link_state: row.link_state.map(Into::into),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantNoteLinkState> for MobilePersonalUiaNoteLinkState {
    fn from(state: AssistantNoteLinkState) -> Self {
        match state {
            AssistantNoteLinkState::Current => Self::Current,
            AssistantNoteLinkState::NeedsReview => Self::NeedsReview,
            AssistantNoteLinkState::Withdrawn => Self::Withdrawn,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantNoteLink> for MobilePersonalUiaNoteLink {
    fn from(link: AssistantNoteLink) -> Self {
        use AssistantNoteLinkKind as Kind;
        use MobilePersonalUiaNoteLinkKind as MobileKind;
        let hidden =
            link.state == AssistantNoteLinkState::Current && link.current_revision.is_none();
        Self {
            kind: match link.kind {
                Kind::Memory => MobileKind::Memory,
                Kind::Job => MobileKind::Job,
                Kind::Goal => MobileKind::Goal,
                Kind::Task => MobileKind::Task,
                Kind::Evidence => MobileKind::Evidence,
            },
            revision: link.revision,
            current_revision: link.current_revision,
            state: if hidden {
                MobilePersonalUiaNoteLinkState::NotVisible
            } else {
                link.state.into()
            },
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantNoteRelation> for MobilePersonalUiaNoteRelation {
    fn from(row: AssistantNoteRelation) -> Self {
        Self {
            topic: row.kind == AssistantNoteRelationKind::Topic,
            id: row.id,
            incoming: row.incoming,
            state: row.state.into(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantLinkedSchedule> for MobilePersonalUiaNoteSchedule {
    fn from(row: AssistantLinkedSchedule) -> Self {
        use AssistantAutomationKind as Kind;
        use AssistantAutomationStatus as State;
        use MobilePersonalUiaNoteScheduleKind as MobileKind;
        use MobilePersonalUiaNoteScheduleStatus as MobileState;
        Self {
            id: row.id,
            revision: row.revision,
            kind: match row.kind {
                Kind::Reminder => MobileKind::Reminder,
                Kind::Research => MobileKind::Research,
                Kind::SetupHealth => MobileKind::SetupHealth,
                Kind::PersonaAnniversary => MobileKind::PersonaAnniversary,
                Kind::Briefing => MobileKind::Briefing,
                Kind::Reflect => MobileKind::Reflect,
                Kind::GoalRevisit => MobileKind::GoalRevisit,
                Kind::Survey => MobileKind::Survey,
            },
            status: match row.status {
                State::Scheduled => MobileState::Scheduled,
                State::Paused => MobileState::Paused,
                State::Cancelled => MobileState::Cancelled,
                State::Finished => MobileState::Finished,
                State::Expired => MobileState::Expired,
                State::SourceChanged => MobileState::SourceChanged,
                State::SourceForgotten => MobileState::SourceForgotten,
                State::Revoked => MobileState::Revoked,
            },
            next_due: row.next_due.map(|time| time.to_string()),
            busy: row.busy,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantScheduleChoice> for MobilePersonalUiaNoteScheduleChoice {
    fn from(choice: AssistantScheduleChoice) -> Self {
        match choice {
            AssistantScheduleChoice::Cancel => Self::Cancel,
            AssistantScheduleChoice::Detach => Self::Detach,
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobilePersonalUiaNoteScheduleChoice> for AssistantScheduleChoice {
    fn from(choice: MobilePersonalUiaNoteScheduleChoice) -> Self {
        match choice {
            MobilePersonalUiaNoteScheduleChoice::Cancel => Self::Cancel,
            MobilePersonalUiaNoteScheduleChoice::Detach => Self::Detach,
        }
    }
}

/// What a checked reply of either notes version proves for the next step.
#[cfg(feature = "onion")]
struct Proof {
    grant: NonZeroU64,
    sharing: NonZeroU64,
    writable: bool,
    expires_at: jiff::Timestamp,
    valid_for_millis: u64,
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    async fn reviewed_workbench(
        &self,
        command: MobilePersonalUiaWorkbenchCommand,
        review: Option<Arc<MobilePersonalUiaWorkbenchReview>>,
    ) -> Result<MobilePersonalUiaWorkbench, Status> {
        use MobilePersonalUiaWorkbenchCommand as Command;
        let started = Instant::now();
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let (grant_revision, sharing_revision, action, until) = if let Some(review) = review {
            if !review.reader.ptr_eq(&Arc::downgrade(&self.reader)) {
                return Err(Status::RefreshRequired);
            }
            let saved = review
                .saved
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
                .ok_or(Status::RefreshRequired)?;
            if let Some((sharing, action)) = saved.runs_action(&command, started)? {
                return self
                    .runs(
                        started,
                        saved.grant,
                        sharing,
                        action,
                        Some(saved.valid_until),
                    )
                    .await;
            }
            if matches!(
                (&saved.page, &command),
                (Page::FullNote { .. }, Command::Related)
            ) {
                return self.related(started, saved).await;
            }
            if saved.page.full() {
                let step = saved.notebook_action(command, started)?;
                let sharing = Some(saved.sharing);
                return self
                    .notebook(started, saved.grant, sharing, step, Some(saved.valid_until))
                    .await;
            }
            (
                saved.grant,
                Some(saved.sharing),
                saved.action(command, started)?,
                Some(saved.valid_until),
            )
        } else {
            // Only a new read is allowed to widen from the prior sharing
            // revision. It obtains a fresh device grant before discovery.
            if let Command::Runs { schedule } = &command {
                let action = RunsAction::Runs {
                    schedule: schedule.clone(),
                    after: None,
                };
                let grant = self.workbench_grant().await?;
                return self.runs(started, grant, None, action, None).await;
            }
            let full = match &command {
                Command::FullNotes { query, archived } => Some(NotebookAction::List {
                    query: query.clone(),
                    archived: *archived,
                    offset: 0,
                }),
                _ => None,
            };
            let initial = match command {
                Command::Notes { query, archived } | Command::FullNotes { query, archived } => {
                    Action::List {
                        query,
                        archived,
                        offset: 0,
                    }
                }
                Command::Scheduled => Action::Scheduled { offset: 0 },
                _ => return Err(Status::RefreshRequired),
            };
            let grant = self.workbench_grant().await?;
            if let Some(list) = full {
                // Only this first read may continue with the first version,
                // which checks its own right again.
                match self
                    .notebook(started, grant, None, (list, None), None)
                    .await
                {
                    Err(status) if older_server(status) => {}
                    reply => return reply,
                }
            }
            (grant, None, initial, None)
        };
        let request = AssistantWorkbenchRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let writing = request.action.writes();
        let list = match &request.action {
            Action::List {
                query, archived, ..
            } => Some((query.clone(), *archived)),
            _ => None,
        };
        let reply = self.exchange_workbench(request, (writing, until)).await?;
        self.project_workbench(started, list, reply)
    }

    async fn workbench_grant(&self) -> Result<NonZeroU64, Status> {
        let request = AssistantPermissionsRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
        };
        Ok(self
            .exchange_permissions(request, false)
            .await?
            .grant_revision)
    }

    /// Without a sharing revision a page of schedules first names the one of
    /// the automation release.
    async fn runs(
        &self,
        started: Instant,
        grant: NonZeroU64,
        sharing: Option<NonZeroU64>,
        action: RunsAction,
        until: Option<Instant>,
    ) -> Result<MobilePersonalUiaWorkbench, Status> {
        let sharing = match sharing {
            Some(sharing) => sharing,
            None => {
                self.runs_step(grant, None, RunsAction::Page { offset: 0 }, until)
                    .await?
                    .sharing_revision
            }
        };
        let reply = self.runs_step(grant, Some(sharing), action, until).await?;
        self.project_runs(started, reply)
    }

    async fn runs_step(
        &self,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: RunsAction,
        until: Option<Instant>,
    ) -> Result<AssistantAutomationReply, Status> {
        let request = AssistantAutomationRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let writing = request.action.writes();
        self.exchange_automation(request, (writing, until)).await
    }

    fn project_runs(
        &self,
        started: Instant,
        reply: AssistantAutomationReply,
    ) -> Result<MobilePersonalUiaWorkbench, Status> {
        use MobilePersonalUiaWorkbenchResult as View;
        let proof = Proof {
            grant: reply.grant_revision,
            sharing: reply.sharing_revision,
            writable: reply.access.save_results,
            expires_at: reply.expires_at,
            valid_for_millis: super::valid_interval(reply.checked_at, reply.expires_at).min(90_000),
        };
        let (result, page) = match reply.result {
            RunsOutcome::Runs {
                schedule,
                rows,
                next,
            } => {
                let runs = rows
                    .iter()
                    .map(|row| saveable(row, proof.writable))
                    .collect::<Vec<_>>();
                let rows = rows
                    .into_iter()
                    .zip(&runs)
                    .map(|(row, run)| MobilePersonalUiaRun::from((row, run.is_some())))
                    .collect();
                (
                    View::Runs {
                        schedule: schedule.clone(),
                        rows,
                        more: next.is_some(),
                    },
                    Some(Page::Runs {
                        schedule,
                        runs,
                        next,
                    }),
                )
            }
            RunsOutcome::Saved {
                schedule,
                note,
                revision,
                replay,
                ..
            } => (
                View::RunSaved {
                    schedule,
                    note,
                    revision,
                    replay,
                },
                None,
            ),
            RunsOutcome::Conflict { id, .. } | RunsOutcome::Protected { id } => {
                (View::RunRefused { schedule: id }, None)
            }
            RunsOutcome::Schedules { .. }
            | RunsOutcome::Review { .. }
            | RunsOutcome::Applied { .. } => return Err(Status::Unavailable),
        };
        self.publish(started, proof, result, page)
    }

    fn project_workbench(
        &self,
        started: Instant,
        list: Option<(String, bool)>,
        reply: AssistantWorkbenchReply,
    ) -> Result<MobilePersonalUiaWorkbench, Status> {
        use MobilePersonalUiaWorkbenchResult as View;
        let proof = Proof {
            grant: reply.grant_revision,
            sharing: reply.sharing_revision,
            writable: reply.writable,
            expires_at: reply.expires_at,
            valid_for_millis: super::valid_interval(reply.checked_at, reply.expires_at).min(90_000),
        };
        let (result, page) = match reply.result {
            Outcome::Notes { rows, next_offset } => {
                let (query, archived) = list.ok_or(Status::Unavailable)?;
                let ids = rows.iter().map(|row| row.id.clone()).collect();
                (
                    View::Notes {
                        rows: rows.into_iter().map(Into::into).collect(),
                        more: next_offset.is_some(),
                    },
                    Some(Page::Notes {
                        query,
                        archived,
                        ids,
                        next: next_offset,
                    }),
                )
            }
            Outcome::Scheduled { rows, next_offset } => {
                let schedules = rows.iter().map(|row| row.id.clone()).collect();
                (
                    View::Scheduled {
                        rows: rows.into_iter().map(Into::into).collect(),
                        more: next_offset.is_some(),
                    },
                    Some(Page::Scheduled {
                        schedules,
                        next: next_offset,
                    }),
                )
            }
            Outcome::Note { note, text } => {
                let note = MobilePersonalUiaNote::from(note);
                let page = Page::Note {
                    id: note.id.clone(),
                    revision: note.revision,
                    protected: note.read_only,
                };
                (View::Note { note, text }, Some(page))
            }
            Outcome::Saved {
                id,
                revision,
                current_revision,
                replay,
                deleted,
            } => (
                View::Saved {
                    id,
                    revision,
                    current_revision,
                    replay,
                    deleted,
                },
                None,
            ),
            Outcome::Conflict {
                id,
                current_revision,
            } => (
                View::Conflict {
                    id,
                    current_revision,
                },
                None,
            ),
            Outcome::Protected { id } => (View::Protected { id }, None),
        };
        self.publish(started, proof, result, page)
    }

    /// Send one full notes request exactly once. `step` carries the action
    /// and the text of a checked item, which the reply does not repeat.
    async fn notebook(
        &self,
        started: Instant,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        step: (NotebookAction, Option<String>),
        until: Option<Instant>,
    ) -> Result<MobilePersonalUiaWorkbench, Status> {
        let (action, item) = step;
        let request = AssistantNotebook2Request {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let writing = request.action.writes();
        let action = request.action.clone();
        let reply = self.exchange_notebook2(request, (writing, until)).await?;
        self.project_notebook(started, (action, item), reply)
    }

    /// Read the references beside the open note. Its page, and what it still
    /// allows, does not change and does not last longer.
    async fn related(
        &self,
        started: Instant,
        saved: Binding,
    ) -> Result<MobilePersonalUiaWorkbench, Status> {
        let Page::FullNote { id, .. } = &saved.page else {
            return Err(Status::RefreshRequired);
        };
        let id = id.clone();
        let left = saved
            .valid_until
            .checked_duration_since(started)
            .and_then(|left| u64::try_from(left.as_millis()).ok())
            .filter(|left| *left > 0)
            .ok_or(Status::RefreshRequired)?;
        let request = AssistantNotebook2Request {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision: saved.grant,
            sharing_revision: Some(saved.sharing),
            action: NotebookAction::Relations { id: id.clone() },
        };
        request.validate().map_err(|_| Status::Denied)?;
        let mut proof = Proof {
            grant: saved.grant,
            sharing: saved.sharing,
            writable: saved.writable,
            expires_at: saved.expires_at,
            valid_for_millis: left,
        };
        let (available, rows, removed, more) = match self
            .exchange_notebook2(request, (false, Some(saved.valid_until)))
            .await
        {
            Ok(reply) => {
                let NotebookOutcome::Relations {
                    rows,
                    removed,
                    more,
                    ..
                } = reply.result
                else {
                    return Err(Status::Unavailable);
                };
                if reply.writable != saved.writable {
                    return Err(Status::RefreshRequired);
                }
                proof.valid_for_millis =
                    left.min(super::valid_interval(reply.checked_at, reply.expires_at));
                (true, rows, removed, more)
            }
            // An older host refuses this read as malformed. That says nothing
            // about the references.
            Err(Status::Unavailable | Status::Unsupported) => (false, Vec::new(), 0, false),
            Err(status) => return Err(status),
        };
        let result = MobilePersonalUiaWorkbenchResult::Related {
            id,
            available,
            rows: rows.into_iter().map(Into::into).collect(),
            removed,
            more,
        };
        self.publish(started, proof, result, Some(saved.page))
    }

    fn project_notebook(
        &self,
        started: Instant,
        step: (NotebookAction, Option<String>),
        reply: AssistantNotebook2Reply,
    ) -> Result<MobilePersonalUiaWorkbench, Status> {
        use MobilePersonalUiaWorkbenchResult as View;
        let mut proof = Proof {
            grant: reply.grant_revision,
            sharing: reply.sharing_revision,
            writable: reply.writable,
            expires_at: reply.expires_at,
            valid_for_millis: super::valid_interval(reply.checked_at, reply.expires_at).min(90_000),
        };
        let (action, item) = step;
        let (result, page) = match (reply.result, action) {
            (
                NotebookOutcome::Notes { rows, next_offset },
                NotebookAction::List {
                    query, archived, ..
                },
            ) => {
                let ids = rows.iter().map(|row| row.id.clone()).collect();
                (
                    View::FullNotes {
                        rows: rows.into_iter().map(Into::into).collect(),
                        more: next_offset.is_some(),
                    },
                    Some(Page::FullNotes {
                        query,
                        archived,
                        ids,
                        next: next_offset,
                    }),
                )
            }
            (
                NotebookOutcome::Note {
                    note,
                    content,
                    schedules,
                    links,
                },
                NotebookAction::Get { .. },
            ) => {
                let page = Page::FullNote {
                    id: note.id.clone(),
                    revision: note.revision,
                    editable: note.editable,
                    items: content
                        .checklist
                        .iter()
                        .map(|item| item.text.clone())
                        .collect(),
                };
                (
                    View::FullNote {
                        note: (*note).into(),
                        content: content.into(),
                        schedules: schedules.into_iter().map(Into::into).collect(),
                        links: links.into_iter().map(Into::into).collect(),
                    },
                    Some(page),
                )
            }
            (
                NotebookOutcome::Review {
                    review,
                    review_until,
                    schedules,
                },
                NotebookAction::Preview { change },
            ) => {
                proof.valid_for_millis = proof
                    .valid_for_millis
                    .min(super::valid_interval(reply.checked_at, review_until));
                let pending = Pending { change, item };
                (
                    View::ChangeReview {
                        id: pending.change.id.clone(),
                        revision: pending.change.expected,
                        change: pending.view()?,
                        choice: pending.change.schedules.map(Into::into),
                        schedules: schedules.into_iter().map(Into::into).collect(),
                    },
                    Some(Page::Change {
                        pending,
                        review,
                        review_until,
                    }),
                )
            }
            // Also the answer to an apply if a schedule was linked after the
            // preview. Nothing was changed then either.
            (
                NotebookOutcome::ChoiceRequired { id, schedules },
                NotebookAction::Preview { change } | NotebookAction::Apply { change, .. },
            ) => {
                let pending = Pending { change, item };
                (
                    View::ScheduleChoice {
                        id,
                        revision: pending.change.expected,
                        change: pending.view()?,
                        schedules: schedules.into_iter().map(Into::into).collect(),
                    },
                    Some(Page::Choice(pending)),
                )
            }
            (
                NotebookOutcome::Applied {
                    id,
                    revision,
                    current_revision,
                    replay,
                    deleted,
                    ..
                },
                NotebookAction::Apply { .. },
            ) => (
                View::Saved {
                    id,
                    revision,
                    current_revision,
                    replay,
                    deleted,
                },
                None,
            ),
            (
                NotebookOutcome::Conflict {
                    id,
                    current_revision,
                },
                NotebookAction::Preview { .. } | NotebookAction::Apply { .. },
            ) => (
                View::Conflict {
                    id,
                    current_revision,
                },
                None,
            ),
            (
                NotebookOutcome::Protected { id },
                NotebookAction::Preview { .. } | NotebookAction::Apply { .. },
            ) => (View::Protected { id }, None),
            _ => return Err(Status::Unavailable),
        };
        self.publish(started, proof, result, page)
    }

    fn publish(
        &self,
        started: Instant,
        proof: Proof,
        result: MobilePersonalUiaWorkbenchResult,
        page: Option<Page>,
    ) -> Result<MobilePersonalUiaWorkbench, Status> {
        use MobilePersonalUiaWorkbenchResult as View;
        let valid_until = started + Duration::from_millis(proof.valid_for_millis);
        if Instant::now() >= valid_until {
            return Err(
                if matches!(result, View::Saved { .. } | View::RunSaved { .. }) {
                    Status::Unconfirmed
                } else {
                    Status::RefreshRequired
                },
            );
        }
        let review = page.map(|page| {
            Arc::new(MobilePersonalUiaWorkbenchReview {
                reader: Arc::downgrade(&self.reader),
                saved: Mutex::new(Some(Binding {
                    grant: proof.grant,
                    sharing: proof.sharing,
                    valid_until,
                    expires_at: proof.expires_at,
                    writable: proof.writable,
                    page,
                })),
            })
        });
        Ok(MobilePersonalUiaWorkbench {
            status: Status::Ready,
            valid_for_millis: proof.valid_for_millis,
            grant_revision: Some(proof.grant.get()),
            sharing_revision: Some(proof.sharing.get()),
            expires_at: Some(proof.expires_at.to_string()),
            writable: proof.writable,
            result: Some(result),
            review,
        })
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    pub async fn workbench(
        &self,
        command: MobilePersonalUiaWorkbenchCommand,
        review: Option<Arc<MobilePersonalUiaWorkbenchReview>>,
    ) -> MobilePersonalUiaWorkbench {
        #[cfg(feature = "onion")]
        let status = match self.reviewed_workbench(command, review).await {
            Ok(view) => return view,
            Err(status) => status,
        };
        #[cfg(not(feature = "onion"))]
        let status = {
            let _ = (command, review);
            Status::Unsupported
        };
        MobilePersonalUiaWorkbench {
            status,
            valid_for_millis: 0,
            grant_revision: None,
            sharing_revision: None,
            expires_at: None,
            writable: false,
            result: None,
            review: None,
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use MobilePersonalUiaWorkbenchCommand as Command;

    fn review(page: Page, writable: bool) -> Binding {
        Binding {
            grant: NonZeroU64::MIN,
            sharing: NonZeroU64::MIN,
            valid_until: Instant::now() + Duration::from_secs(90),
            expires_at: jiff::Timestamp::MAX,
            writable,
            page,
        }
    }

    #[test]
    fn only_a_fresh_unprotected_writable_note_can_change_its_exact_revision() {
        for (writable, protected) in [(true, false), (false, false), (true, true)] {
            let item = review(
                Page::Note {
                    id: "original".into(),
                    revision: 17,
                    protected,
                },
                writable,
            );
            let now = Instant::now();
            let save = || Command::Save { text: "new".into() };
            assert!(item.action(save(), item.valid_until).is_err());
            assert!(item.action(Command::Delete, item.valid_until).is_err());
            assert!(
                item.action(
                    Command::Create {
                        id: "other".into(),
                        text: "new".into()
                    },
                    now
                )
                .is_err()
            );
            if writable && !protected {
                assert!(
                    matches!(item.action(save(), now), Ok(Action::Save { id, expected: 17, text })
                    if id == "original" && text == "new")
                );
                assert!(
                    matches!(item.action(Command::Delete, now), Ok(Action::Delete { id, expected: 17 })
                    if id == "original")
                );
            } else {
                assert!(item.action(save(), now).is_err());
                assert!(item.action(Command::Delete, now).is_err());
            }
        }
    }

    #[test]
    fn page_navigation_pins_filters_offsets_and_returned_ids() {
        let listing = review(
            Page::Notes {
                query: "needle".into(),
                archived: true,
                ids: vec!["a".into(), "b".into()],
                next: Some(20),
            },
            false,
        );
        let now = Instant::now();
        assert!(matches!(listing.action(Command::Next, now),
            Ok(Action::List { query, archived: true, offset: 20 }) if query == "needle"));
        assert!(
            matches!(listing.action(Command::Open { index: 1 }, now), Ok(Action::Get { id }) if id == "b")
        );
        assert!(listing.action(Command::Open { index: 2 }, now).is_err());
        assert!(
            listing
                .action(
                    Command::Create {
                        id: "c".into(),
                        text: "test".into()
                    },
                    now
                )
                .is_err()
        );
        let schedule = review(
            Page::Scheduled {
                schedules: Vec::new(),
                next: None,
            },
            true,
        );
        assert!(schedule.action(Command::Next, now).is_err());
        assert!(schedule.action(Command::Open { index: 0 }, now).is_err());
        assert!(schedule.action(Command::Delete, now).is_err());
    }

    fn content(text: &str) -> MobilePersonalUiaNoteContent {
        MobilePersonalUiaNoteContent {
            title: Some("Trip".into()),
            text: text.into(),
            tags: vec!["a, b".into()],
            checklist: vec![MobilePersonalUiaChecklistItem {
                text: "passport".into(),
                done: true,
            }],
        }
    }

    fn save(expected: u64, schedules: Option<AssistantScheduleChoice>) -> Pending {
        Pending {
            change: AssistantNotebook2Change {
                id: "trip".into(),
                expected,
                edit: Edit::Save {
                    content: content("old").into(),
                },
                schedules,
            },
            item: None,
        }
    }

    fn listing() -> Page {
        Page::FullNotes {
            query: "needle".into(),
            archived: true,
            ids: vec!["a".into(), "b".into()],
            next: Some(20),
        }
    }

    fn opened(editable: bool) -> Page {
        Page::FullNote {
            id: "trip".into(),
            revision: 17,
            editable,
            items: vec!["passport".into(), "ticket".into()],
        }
    }

    fn proposed(pending: Pending) -> Page {
        Page::Change {
            pending,
            review: "cd".repeat(32),
            review_until: jiff::Timestamp::UNIX_EPOCH,
        }
    }

    fn runs_page() -> Page {
        Page::Runs {
            schedule: "watch".into(),
            runs: vec![Some(WorkId::from_str("work:2")), None],
            next: Some(WorkId::from_str("work:1")),
        }
    }

    #[test]
    fn a_page_of_schedules_opens_only_the_runs_of_a_listed_one() {
        let now = Instant::now();
        let page = review(
            Page::Scheduled {
                schedules: vec!["trip".into(), "watch".into()],
                next: None,
            },
            true,
        );
        // The sharing revision of the notebook is not one of the runs.
        assert!(matches!(
            page.runs_action(&Command::Open { index: 1 }, now),
            Ok(Some((None, RunsAction::Runs { schedule, after: None }))) if schedule == "watch"
        ));
        assert!(matches!(
            page.runs_action(&Command::Open { index: 2 }, now),
            Err(Status::RefreshRequired)
        ));
        assert!(matches!(
            page.runs_action(&Command::Open { index: 1 }, page.valid_until),
            Err(Status::RefreshRequired)
        ));
        assert!(matches!(
            page.runs_action(&Command::SaveRun { index: 0 }, now),
            Ok(None)
        ));
        assert!(matches!(
            page.action(Command::SaveRun { index: 0 }, now),
            Err(Status::Denied)
        ));
    }

    #[test]
    fn only_a_listed_result_can_be_saved_and_only_while_writable() {
        let now = Instant::now();
        let page = review(runs_page(), true);
        assert!(matches!(
            page.runs_action(&Command::Next, now),
            Ok(Some((Some(_), RunsAction::Runs { schedule, after: Some(after) })))
                if schedule == "watch" && after.as_str() == "work:1"
        ));
        assert!(matches!(
            page.runs_action(&Command::SaveRun { index: 0 }, now),
            Ok(Some((Some(_), RunsAction::SaveResult { schedule, run })))
                if schedule == "watch" && run.as_str() == "work:2"
        ));
        assert!(matches!(
            page.runs_action(&Command::SaveRun { index: 1 }, now),
            Err(Status::Denied)
        ));
        for (index, at) in [(2, now), (0, page.valid_until)] {
            assert!(matches!(
                page.runs_action(&Command::SaveRun { index }, at),
                Err(Status::RefreshRequired)
            ));
        }
        let read = review(runs_page(), false);
        assert!(matches!(
            read.runs_action(&Command::SaveRun { index: 0 }, now),
            Ok(None)
        ));
        assert!(matches!(
            read.action(Command::SaveRun { index: 0 }, now),
            Err(Status::Denied)
        ));
        for command in [
            Command::Save { text: "new".into() },
            Command::Delete,
            Command::Open { index: 0 },
        ] {
            assert!(matches!(page.runs_action(&command, now), Ok(None)));
            assert!(page.action(command, now).is_err());
        }
    }

    #[test]
    fn a_gap_is_shown_as_a_gap_and_cannot_be_saved() -> Result<(), Box<dyn std::error::Error>> {
        let mut row = AssistantRunRow {
            work: WorkId::try_from_str("work:1")?,
            due_at: jiff::Timestamp::UNIX_EPOCH,
            completed_at: jiff::Timestamp::UNIX_EPOCH,
            outcome: AssistantRunOutcome::Unavailable {
                gap: AssistantRunGap::Timeout,
            },
            report: None,
            saved_note: None,
        };
        assert!(saveable(&row, true).is_none());
        let shown = MobilePersonalUiaRun::from((row.clone(), false));
        assert!(matches!(
            shown.outcome,
            MobilePersonalUiaRunOutcome::Unavailable {
                gap: MobilePersonalUiaRunGap::Timeout
            }
        ));
        assert!(shown.report.is_none() && !shown.can_save);
        for (evidence, expected) in [
            (AssistantEvidenceState::Available, true),
            (AssistantEvidenceState::Withdrawn, false),
            (AssistantEvidenceState::Expired, false),
        ] {
            row.outcome = AssistantRunOutcome::Measured {
                url: "https://example.org/news".into(),
                observed_at: jiff::Timestamp::UNIX_EPOCH,
                change: AssistantRunChange::Baseline,
                compared_with: None,
                digest: harw_types::ContentDigest::of(b"page"),
                evidence,
                excerpt: None,
            };
            assert_eq!(saveable(&row, true).is_some(), expected);
            assert!(saveable(&row, false).is_none());
        }
        row.saved_note = Some("run-1".into());
        assert!(saveable(&row, true).is_none());
        Ok(())
    }

    fn full_edits() -> Vec<Command> {
        vec![
            Command::NewNote {
                id: "c".into(),
                content: content("new"),
            },
            Command::EditNote {
                content: content("new"),
            },
            Command::CheckItem {
                index: 0,
                done: true,
            },
            Command::PinNote { pinned: true },
            Command::ArchiveNote { archived: true },
            Command::DeleteNote,
            Command::ChooseSchedules {
                choice: MobilePersonalUiaNoteScheduleChoice::Cancel,
            },
            Command::ApplyChange,
        ]
    }

    #[test]
    fn full_pages_pin_filters_ids_revisions_and_checklist_items() {
        let now = Instant::now();
        let list = review(listing(), true);
        assert!(matches!(list.notebook_action(Command::Next, now),
            Ok((NotebookAction::List { query, archived: true, offset: 20 }, None)) if query == "needle"));
        assert!(
            matches!(list.notebook_action(Command::Open { index: 1 }, now),
            Ok((NotebookAction::Get { id }, None)) if id == "b")
        );
        assert!(matches!(
            list.notebook_action(Command::Open { index: 2 }, now),
            Err(Status::RefreshRequired)
        ));
        let create = || Command::NewNote {
            id: "c".into(),
            content: content("new"),
        };
        assert!(
            matches!(list.notebook_action(create(), now), Ok((NotebookAction::Preview { change }, None))
            if change.id == "c" && change.expected == 0 && change.schedules.is_none())
        );
        assert!(matches!(
            review(listing(), false).notebook_action(create(), now),
            Err(Status::Denied)
        ));

        let note = review(opened(true), true);
        assert!(matches!(
            note.notebook_action(Command::CheckItem { index: 1, done: true }, now),
            Ok((NotebookAction::Preview { change }, Some(item))) if item == "ticket"
                && change.id == "trip" && change.expected == 17 && change.schedules.is_none()
                && change.edit == (Edit::Check { index: 1, done: true })
        ));
        assert!(matches!(
            note.notebook_action(
                Command::CheckItem {
                    index: 2,
                    done: true
                },
                now
            ),
            Err(Status::RefreshRequired)
        ));
        assert!(matches!(
            note.notebook_action(Command::DeleteNote, now),
            Ok((NotebookAction::Preview { change }, None)) if change.id == "trip"
                && change.expected == 17 && change.edit == (Edit::Delete {})
        ));
        assert!(matches!(
            note.notebook_action(Command::DeleteNote, note.valid_until),
            Err(Status::RefreshRequired)
        ));
        for (editable, writable) in [(false, true), (true, false)] {
            let locked = review(opened(editable), writable);
            for command in full_edits() {
                assert!(matches!(
                    locked.notebook_action(command, now),
                    Err(Status::Denied)
                ));
            }
        }
    }

    #[test]
    fn the_two_note_versions_never_accept_each_others_edits() {
        let now = Instant::now();
        for page in [
            listing(),
            opened(true),
            Page::Choice(save(17, None)),
            proposed(save(17, None)),
        ] {
            assert!(page.full());
            let full = review(page, true);
            for command in [
                Command::Create {
                    id: "c".into(),
                    text: "new".into(),
                },
                Command::Save { text: "new".into() },
                Command::Delete,
            ] {
                assert!(matches!(
                    full.notebook_action(command, now),
                    Err(Status::Denied)
                ));
            }
        }
        for page in [
            Page::Notes {
                query: String::new(),
                archived: false,
                ids: vec!["a".into()],
                next: None,
            },
            Page::Note {
                id: "a".into(),
                revision: 1,
                protected: false,
            },
            Page::Scheduled {
                schedules: vec!["a".into()],
                next: None,
            },
            runs_page(),
        ] {
            assert!(!page.full());
            let first = review(page, true);
            for command in full_edits() {
                assert!(first.action(command, now).is_err());
            }
        }
    }

    #[test]
    fn only_the_exact_reviewed_change_can_be_applied() {
        let now = Instant::now();
        let pending = save(17, Some(AssistantScheduleChoice::Detach));
        let change = review(proposed(pending.clone()), true);
        assert!(matches!(
            change.notebook_action(Command::ApplyChange, now),
            Ok((NotebookAction::Apply { change, review, review_until }, None))
                if change == pending.change && review == "cd".repeat(32)
                    && review_until == jiff::Timestamp::UNIX_EPOCH
        ));
        for page in [listing(), opened(true), Page::Choice(save(17, None))] {
            assert!(matches!(
                review(page, true).notebook_action(Command::ApplyChange, now),
                Err(Status::Denied)
            ));
        }
        assert!(matches!(
            review(proposed(pending.clone()), false).notebook_action(Command::ApplyChange, now),
            Err(Status::Denied)
        ));

        let choose = || Command::ChooseSchedules {
            choice: MobilePersonalUiaNoteScheduleChoice::Detach,
        };
        let choice = review(Page::Choice(save(17, None)), true);
        assert!(matches!(choice.notebook_action(choose(), now),
            Ok((NotebookAction::Preview { change }, None)) if change == pending.change));
        for page in [listing(), opened(true), proposed(pending.clone())] {
            assert!(matches!(
                review(page, true).notebook_action(choose(), now),
                Err(Status::Denied)
            ));
        }
    }

    #[test]
    fn editing_again_keeps_the_note_and_clears_the_schedule_choice() {
        let now = Instant::now();
        let again = || Command::EditNote {
            content: content("new"),
        };
        let pending = save(17, Some(AssistantScheduleChoice::Cancel));
        for page in [Page::Choice(pending.clone()), proposed(pending)] {
            assert!(matches!(
                review(page, true).notebook_action(again(), now),
                Ok((NotebookAction::Preview { change }, None)) if change.id == "trip"
                    && change.expected == 17 && change.schedules.is_none()
                    && matches!(&change.edit, Edit::Save { content } if content.text == "new")
            ));
        }
        let mut pin = save(17, None);
        pin.change.edit = Edit::Pin { pinned: true };
        for page in [Page::Choice(pin.clone()), proposed(pin)] {
            assert!(matches!(
                review(page, true).notebook_action(again(), now),
                Err(Status::Denied)
            ));
        }
    }

    #[test]
    fn only_a_refused_feature_is_an_older_server() {
        assert!(older_server(Status::Denied));
        assert!(older_server(Status::Unsupported));
        for status in [
            Status::Ready,
            Status::Applied,
            Status::Revoked,
            Status::Busy,
            Status::Unavailable,
            Status::RefreshRequired,
            Status::Unconfirmed,
        ] {
            assert!(!older_server(status));
        }
    }

    #[test]
    fn a_link_out_of_sight_is_neither_current_nor_gone() {
        use MobilePersonalUiaNoteLinkState as View;
        let link = |state, current_revision| {
            let target = (state != AssistantNoteLinkState::Withdrawn).then(|| "00aa".to_owned());
            MobilePersonalUiaNoteLink::from(AssistantNoteLink {
                kind: AssistantNoteLinkKind::Task,
                target,
                revision: Some(2),
                current_revision,
                state,
            })
            .state
        };
        assert_eq!(
            link(AssistantNoteLinkState::Current, Some(2)),
            View::Current
        );
        assert_eq!(
            link(AssistantNoteLinkState::Current, None),
            View::NotVisible
        );
        assert_eq!(
            link(AssistantNoteLinkState::NeedsReview, Some(3)),
            View::NeedsReview
        );
        assert_eq!(
            link(AssistantNoteLinkState::Withdrawn, None),
            View::Withdrawn
        );
    }

    #[test]
    fn a_pending_change_shows_what_will_be_sent() {
        use MobilePersonalUiaNoteChange as View;
        assert!(
            matches!(save(0, None).view(), Ok(View::Create { content }) if content.text == "old")
        );
        assert!(matches!(save(17, None).view(), Ok(View::Save { content })
            if content.tags == ["a, b"] && content.checklist.len() == 1));
        let mut check = save(17, None);
        check.change.edit = Edit::Check {
            index: 1,
            done: true,
        };
        assert!(matches!(check.view(), Err(Status::Unavailable)));
        check.item = Some("ticket".into());
        assert!(matches!(check.view(), Ok(View::Check { item, done: true }) if item == "ticket"));
    }
}
