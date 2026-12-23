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
//!
//! A link target comes only from a list that this device reads for it. Facts,
//! goals, tasks, runs and topics keep the sharing revision of their own
//! release, which never enters a notebook request.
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
        AssistantLinkedSchedule, AssistantMemoryAction, AssistantMemoryReply,
        AssistantMemoryRequest, AssistantMemoryResult, AssistantNoteAuthor, AssistantNoteContent,
        AssistantNoteLink, AssistantNoteLinkKind, AssistantNoteLinkRef as LinkRef,
        AssistantNoteLinkState, AssistantNoteRelation, AssistantNoteRelationKind, AssistantNoteRow,
        AssistantNoteTarget as LinkTarget, AssistantNotebook2Action as NotebookAction,
        AssistantNotebook2Change, AssistantNotebook2Edit as Edit, AssistantNotebook2Reply,
        AssistantNotebook2Request, AssistantNotebook2Result as NotebookOutcome,
        AssistantNotebook2Row, AssistantPermissionsRequest, AssistantPlanningAction,
        AssistantPlanningRequest, AssistantPlanningResult, AssistantResearchReport,
        AssistantRunChange, AssistantRunGap, AssistantRunOutcome, AssistantRunRow,
        AssistantScheduleChoice, AssistantScheduleKind, AssistantScheduleRow,
        AssistantScheduleStatus, AssistantTopicState, AssistantTopicsAction, AssistantTopicsReply,
        AssistantTopicsRequest, AssistantTopicsResult, AssistantWorkbenchAction as Action,
        AssistantWorkbenchReply, AssistantWorkbenchRequest, AssistantWorkbenchResult as Outcome,
    },
    harw_types::WorkId,
    std::{
        num::NonZeroU64,
        sync::{Mutex, Weak},
        time::{Duration, Instant},
    },
};

/// `FullNotes` falls back to the first notes version on an older server. The
/// commands from `NewNote` to `ChooseSchedules` and from `LinkTarget` to
/// `MakeTask` only request a preview. `ApplyChange` is the only write among the
/// full note commands.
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
    /// Research topics whose links can change, from the list of full notes.
    Topics,
    /// What the open note, or the subject of the shown targets, can be linked
    /// with. Only notes and facts use the query.
    LinkTargets {
        kind: MobilePersonalUiaNoteTargetKind,
        query: String,
    },
    /// The same for one listed topic.
    TopicTargets {
        index: u32,
        kind: MobilePersonalUiaNoteTargetKind,
        query: String,
    },
    /// The runs of a listed schedule.
    OpenTarget {
        index: u32,
    },
    /// `source` means that the note rests on the target.
    LinkTarget {
        index: u32,
        source: bool,
    },
    /// Remove the link of a topic to a listed target. The server does not list
    /// the links of a topic.
    UnlinkTarget {
        index: u32,
    },
    RemoveLink {
        index: u32,
    },
    /// Remove the link to a note that `Related` listed.
    RemoveRelation {
        index: u32,
    },
    /// Remove the only link to a deleted note.
    RemoveWithdrawnNote,
    /// Memories of this device that can take a new fact.
    MemorySpaces,
    /// Save the open note under this new name in a listed memory.
    RememberNote {
        index: u32,
        fact: String,
    },
    /// Propose a draft task. None uses the title or text of the note.
    MakeTask {
        objective: Option<String>,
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
    /// Not available means that the topics could not be read, which is not an
    /// empty list. The same holds for the next two results.
    Topics {
        rows: Vec<MobilePersonalUiaNoteTopic>,
        more: bool,
        available: bool,
    },
    Targets {
        kind: MobilePersonalUiaNoteTargetKind,
        /// Title of the topic to link. None is the open note.
        topic: Option<String>,
        rows: Vec<MobilePersonalUiaNoteTarget>,
        more: bool,
        available: bool,
    },
    Spaces {
        rows: Vec<String>,
        available: bool,
    },
    /// A change of a link or a new fact or task did not go through.
    ChangeHeld {
        id: String,
        revision: u64,
        change: MobilePersonalUiaNoteChange,
        reason: MobilePersonalUiaNoteHold,
    },
}

/// A run is reached through its schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaNoteTargetKind {
    Note,
    Memory,
    Goal,
    Task,
    Run,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaNoteHold {
    /// Refused for this device. The server never tells whether the target is
    /// missing or hidden.
    Protected,
    /// The server does not offer this or a right is missing. Only a preview
    /// was asked for, so nothing was changed.
    Unavailable,
    /// The fact or task may exist already. Only `ApplyChange` answers this.
    Unfinished,
}

/// The target itself stays in Rust and is chosen by its position.
#[derive(Clone, uniffi::Record)]
pub struct MobilePersonalUiaNoteTarget {
    pub label: String,
    pub detail: Option<String>,
    /// A schedule whose runs can be listed. It is no target itself.
    pub opens: bool,
}

#[derive(Clone, uniffi::Record)]
pub struct MobilePersonalUiaNoteTopic {
    pub title: String,
    pub revision: u64,
    pub closed: bool,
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
    #[uniffi(default = false)]
    pub removable: bool,
}

/// Another note or a research topic. A topic only ever points here.
#[derive(Clone, uniffi::Record)]
pub struct MobilePersonalUiaNoteRelation {
    pub topic: bool,
    pub id: String,
    pub incoming: bool,
    pub state: MobilePersonalUiaNoteLinkState,
    #[uniffi(default = false)]
    pub removable: bool,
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
    Link {
        kind: MobilePersonalUiaNoteTargetKind,
        label: String,
        /// The note rests on the target.
        source: bool,
        /// The changed entry is a research topic, not a note.
        topic: bool,
    },
    Unlink {
        /// None is a job, which only the owner device can link.
        kind: Option<MobilePersonalUiaNoteTargetKind>,
        /// None only for the link to a deleted note.
        label: Option<String>,
        /// The label is the number of the link in the list of the note.
        listed: bool,
        topic: bool,
    },
    Remember {
        space: String,
        fact: String,
    },
    Task {
        objective: Option<String>,
    },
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
        archived: bool,
        /// Checklist texts in order.
        items: Vec<String>,
        /// How to remove each shown link, see `removals`.
        links: Vec<Option<LinkRef>>,
        /// The same for each row of `Related`, once it was read.
        relations: Vec<Option<LinkTarget>>,
        /// `Related` found exactly one link to a deleted note.
        lost: bool,
    },
    Topics {
        /// Belongs to the topics.
        sharing: NonZeroU64,
        topics: Vec<Subject>,
        next: Option<u16>,
    },
    Targets {
        subject: Subject,
        /// Belongs to the listed domain. None after a refused read.
        sharing: Option<NonZeroU64>,
        targets: Vec<Choice>,
        next: Option<Listing>,
    },
    /// Memories that can take the open note as a fact.
    Spaces {
        id: String,
        revision: u64,
        spaces: Vec<String>,
    },
    /// Refused until the owner decides about linked schedules.
    Choice(Pending),
    /// Accepted by the host and ready to be applied unchanged.
    Change {
        pending: Pending,
        review: String,
        review_until: jiff::Timestamp,
        /// An earlier confirmation may have created the fact or task. Only the
        /// identical one can follow.
        unfinished: bool,
    },
}

#[cfg(feature = "onion")]
impl Page {
    fn full(&self) -> bool {
        matches!(
            self,
            Self::FullNotes { .. }
                | Self::FullNote { .. }
                | Self::Topics { .. }
                | Self::Targets { .. }
                | Self::Spaces { .. }
                | Self::Choice(_)
                | Self::Change { .. }
        )
    }
}

/// The entry whose links change.
#[cfg(feature = "onion")]
#[derive(Clone)]
enum Subject {
    Note {
        id: String,
        revision: u64,
    },
    Topic {
        id: String,
        revision: u64,
        title: String,
    },
}

#[cfg(feature = "onion")]
impl Subject {
    fn topic(&self) -> Option<&str> {
        match self {
            Self::Note { .. } => None,
            Self::Topic { title, .. } => Some(title),
        }
    }

    fn preview(
        &self,
        edit: Edit,
        label: String,
    ) -> Result<(NotebookAction, Option<String>), Status> {
        let (Self::Note { id, revision } | Self::Topic { id, revision, .. }) = self;
        ask(id, *revision, edit, Some(label))
    }
}

/// One row to choose from. The app sees only its texts.
#[cfg(feature = "onion")]
struct Choice {
    label: String,
    detail: Option<String>,
    pick: Pick,
}

#[cfg(feature = "onion")]
enum Pick {
    Target(LinkTarget),
    /// Leads to the runs of this schedule.
    Schedule(String),
}

#[cfg(feature = "onion")]
impl Choice {
    /// The target with the text that names it in the review.
    fn target(&self) -> Result<(LinkTarget, String), Status> {
        let Pick::Target(target) = &self.pick else {
            return Err(Status::Denied);
        };
        let label = match &self.detail {
            Some(detail) => format!("{} · {detail}", self.label),
            None => self.label.clone(),
        };
        Ok((target.clone(), label))
    }
}

#[cfg(feature = "onion")]
impl From<&Choice> for MobilePersonalUiaNoteTarget {
    fn from(row: &Choice) -> Self {
        Self {
            label: row.label.clone(),
            detail: row.detail.clone(),
            opens: matches!(row.pick, Pick::Schedule(_)),
        }
    }
}

/// One page of possible targets in the release that shows them.
#[cfg(feature = "onion")]
#[derive(Clone)]
enum Listing {
    Notes {
        query: String,
        offset: u16,
    },
    Facts {
        query: String,
        offset: u16,
    },
    Goal,
    Tasks {
        offset: u16,
    },
    Schedules {
        offset: u16,
    },
    Runs {
        schedule: String,
        after: Option<WorkId>,
    },
}

#[cfg(feature = "onion")]
impl Listing {
    fn first(kind: MobilePersonalUiaNoteTargetKind, query: &str) -> Self {
        use MobilePersonalUiaNoteTargetKind as Kind;
        let query = query.to_owned();
        match kind {
            Kind::Note => Self::Notes { query, offset: 0 },
            Kind::Memory => Self::Facts { query, offset: 0 },
            Kind::Goal => Self::Goal,
            Kind::Task => Self::Tasks { offset: 0 },
            Kind::Run => Self::Schedules { offset: 0 },
        }
    }

    fn kind(&self) -> MobilePersonalUiaNoteTargetKind {
        use MobilePersonalUiaNoteTargetKind as Kind;
        match self {
            Self::Notes { .. } => Kind::Note,
            Self::Facts { .. } => Kind::Memory,
            Self::Goal => Kind::Goal,
            Self::Tasks { .. } => Kind::Task,
            Self::Schedules { .. } | Self::Runs { .. } => Kind::Run,
        }
    }
}

/// Targets of one checked answer of their own domain.
#[cfg(feature = "onion")]
struct Found {
    sharing: NonZeroU64,
    checked_at: jiff::Timestamp,
    expires_at: jiff::Timestamp,
    targets: Vec<Choice>,
    next: Option<Listing>,
}

/// A read beside the notebook. It names a sharing revision only if the page
/// already has the one of that domain.
#[cfg(feature = "onion")]
enum Beside {
    Topics {
        sharing: Option<NonZeroU64>,
        offset: u16,
    },
    Targets {
        subject: Subject,
        sharing: Option<NonZeroU64>,
        listing: Listing,
    },
    Spaces {
        id: String,
        revision: u64,
    },
}

#[cfg(feature = "onion")]
fn chosen<T>(rows: &[T], index: u32) -> Result<&T, Status> {
    usize::try_from(index)
        .ok()
        .and_then(|index| rows.get(index))
        .ok_or(Status::RefreshRequired)
}

/// Preview of a link, fact or task. The wire check refuses a bad name, a
/// source that cannot be one and any choice of schedules for a topic.
#[cfg(feature = "onion")]
fn ask(
    id: &str,
    expected: u64,
    edit: Edit,
    item: Option<String>,
) -> Result<(NotebookAction, Option<String>), Status> {
    let pending = Pending {
        change: AssistantNotebook2Change {
            id: id.to_owned(),
            expected,
            edit,
            schedules: None,
        },
        item,
    };
    if pending.change.valid() {
        Ok(pending.preview())
    } else {
        Err(Status::Denied)
    }
}

/// How to remove each listed link. None if this list does not prove that
/// exactly one link matches.
#[cfg(feature = "onion")]
fn removals(links: &[AssistantNoteLink]) -> Vec<Option<LinkRef>> {
    let named = links
        .iter()
        .map(|link| match &link.target {
            Some(target) => LinkRef::Row {
                link: link.kind,
                target: target.clone(),
            },
            None => LinkRef::Withdrawn {
                link: Some(link.kind),
            },
        })
        .collect::<Vec<_>>();
    let single = |link: &LinkRef| named.iter().filter(|other| *other == link).count() == 1;
    named
        .iter()
        .map(|link| single(link).then(|| link.clone()))
        .collect()
}

/// Only an outgoing link to a note belongs to the open note.
#[cfg(feature = "onion")]
fn own_links(rows: &[AssistantNoteRelation]) -> Vec<Option<LinkTarget>> {
    rows.iter()
        .map(|row| {
            (!row.incoming && row.kind == AssistantNoteRelationKind::Note)
                .then(|| LinkTarget::Note { id: row.id.clone() })
        })
        .collect()
}

/// An older server refuses these edits, and their target can be hidden.
#[cfg(feature = "onion")]
fn linking(edit: &Edit) -> bool {
    matches!(
        edit,
        Edit::Link { .. } | Edit::Unlink { .. } | Edit::Remember { .. } | Edit::Task { .. }
    )
}

/// What a failed request about such an edit means. The host creates a fact or
/// task before it saves the note, and it can also refuse after that.
#[cfg(feature = "onion")]
fn hold(edit: &Edit, applying: bool, status: Status) -> Result<MobilePersonalUiaNoteHold, Status> {
    if !linking(edit) {
        return Err(status);
    }
    match status {
        Status::Unavailable | Status::Unsupported | Status::Denied if !applying => {
            Ok(MobilePersonalUiaNoteHold::Unavailable)
        }
        Status::Unconfirmed | Status::Denied | Status::Busy
            if applying && matches!(edit, Edit::Remember { .. } | Edit::Task { .. }) =>
        {
            Ok(MobilePersonalUiaNoteHold::Unfinished)
        }
        Status::Denied | Status::Busy | Status::Revoked if applying => Err(Status::Unconfirmed),
        status => Err(status),
    }
}

/// The change of a step, and after its review what the identical confirmation
/// needs.
#[cfg(feature = "onion")]
type Kept = (Pending, Option<(String, jiff::Timestamp)>);

#[cfg(feature = "onion")]
fn kept((action, item): &(NotebookAction, Option<String>)) -> Option<Kept> {
    let (change, confirmed) = match action {
        NotebookAction::Preview { change } => (change, None),
        NotebookAction::Apply {
            change,
            review,
            review_until,
        } => (change, Some((review.clone(), *review_until))),
        NotebookAction::List { .. }
        | NotebookAction::Get { .. }
        | NotebookAction::Relations { .. } => return None,
    };
    let pending = Pending {
        change: change.clone(),
        item: item.clone(),
    };
    Some((pending, confirmed))
}

#[cfg(feature = "onion")]
impl From<&LinkTarget> for MobilePersonalUiaNoteTargetKind {
    fn from(target: &LinkTarget) -> Self {
        match target {
            LinkTarget::Note { .. } => Self::Note,
            LinkTarget::Memory { .. } => Self::Memory,
            LinkTarget::Goal { .. } => Self::Goal,
            LinkTarget::Task { .. } => Self::Task,
            LinkTarget::Evidence { .. } => Self::Run,
        }
    }
}

/// None is a job.
#[cfg(feature = "onion")]
fn linked_kind(kind: AssistantNoteLinkKind) -> Option<MobilePersonalUiaNoteTargetKind> {
    match kind {
        AssistantNoteLinkKind::Memory => Some(MobilePersonalUiaNoteTargetKind::Memory),
        AssistantNoteLinkKind::Goal => Some(MobilePersonalUiaNoteTargetKind::Goal),
        AssistantNoteLinkKind::Task => Some(MobilePersonalUiaNoteTargetKind::Task),
        AssistantNoteLinkKind::Evidence => Some(MobilePersonalUiaNoteTargetKind::Run),
        AssistantNoteLinkKind::Job => None,
    }
}

/// The exact change sent to the host, with a text for display: a checked item,
/// the name of a link target or the number of a listed link. The wire names
/// these only by an index or an opaque handle.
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
            Edit::Link {
                target,
                source,
                topic,
            } => View::Link {
                kind: target.into(),
                label: self.item.clone().ok_or(Status::Unavailable)?,
                source: *source,
                topic: *topic,
            },
            Edit::Unlink { link, topic } => {
                let (kind, listed) = match link {
                    LinkRef::Target { target } => (Some(target.into()), false),
                    LinkRef::Row { link, .. } | LinkRef::Withdrawn { link: Some(link) } => {
                        (linked_kind(*link), true)
                    }
                    LinkRef::Withdrawn { link: None } => {
                        return Ok(View::Unlink {
                            kind: Some(MobilePersonalUiaNoteTargetKind::Note),
                            label: None,
                            listed: false,
                            topic: *topic,
                        });
                    }
                };
                View::Unlink {
                    kind,
                    label: Some(self.item.clone().ok_or(Status::Unavailable)?),
                    listed,
                    topic: *topic,
                }
            }
            Edit::Remember { space, fact } => View::Remember {
                space: space.clone(),
                fact: fact.clone(),
            },
            Edit::Task { objective } => View::Task {
                objective: objective.clone(),
            },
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
    /// This page as it is, for the time that it still has.
    fn proof(&self, started: Instant) -> Result<Proof, Status> {
        let left = self
            .valid_until
            .checked_duration_since(started)
            .and_then(|left| u64::try_from(left.as_millis()).ok())
            .filter(|left| *left > 0)
            .ok_or(Status::RefreshRequired)?;
        Ok(Proof {
            grant: self.grant,
            sharing: self.sharing,
            writable: self.writable,
            expires_at: self.expires_at,
            valid_for_millis: left,
        })
    }

    /// The next read beside the notebook, or None for a step of the notebook
    /// itself.
    fn beside(
        &self,
        command: &MobilePersonalUiaWorkbenchCommand,
        now: Instant,
    ) -> Result<Option<Beside>, Status> {
        use MobilePersonalUiaWorkbenchCommand as Command;
        if now >= self.valid_until {
            return Err(Status::RefreshRequired);
        }
        Ok(Some(match (&self.page, command) {
            (Page::FullNotes { .. }, Command::Topics) if self.writable => Beside::Topics {
                sharing: None,
                offset: 0,
            },
            (
                Page::Topics {
                    sharing,
                    next: Some(offset),
                    ..
                },
                Command::Next,
            ) => Beside::Topics {
                sharing: Some(*sharing),
                offset: *offset,
            },
            (Page::Topics { topics, .. }, Command::TopicTargets { index, kind, query })
                if self.writable =>
            {
                Beside::Targets {
                    subject: chosen(topics, *index)?.clone(),
                    sharing: None,
                    listing: Listing::first(*kind, query),
                }
            }
            (
                Page::FullNote {
                    id,
                    revision,
                    editable: true,
                    ..
                },
                Command::LinkTargets { kind, query },
            ) if self.writable => Beside::Targets {
                subject: Subject::Note {
                    id: id.clone(),
                    revision: *revision,
                },
                sharing: None,
                listing: Listing::first(*kind, query),
            },
            (Page::Targets { subject, .. }, Command::LinkTargets { kind, query })
                if self.writable =>
            {
                Beside::Targets {
                    subject: subject.clone(),
                    sharing: None,
                    listing: Listing::first(*kind, query),
                }
            }
            (
                Page::Targets {
                    subject,
                    sharing,
                    next: Some(next),
                    ..
                },
                Command::Next,
            ) => Beside::Targets {
                subject: subject.clone(),
                sharing: *sharing,
                listing: next.clone(),
            },
            (
                Page::Targets {
                    subject,
                    sharing,
                    targets,
                    ..
                },
                Command::OpenTarget { index },
            ) => {
                let Pick::Schedule(schedule) = &chosen(targets, *index)?.pick else {
                    return Err(Status::Denied);
                };
                Beside::Targets {
                    subject: subject.clone(),
                    sharing: *sharing,
                    listing: Listing::Runs {
                        schedule: schedule.clone(),
                        after: None,
                    },
                }
            }
            (
                Page::FullNote {
                    id,
                    revision,
                    editable: true,
                    archived: false,
                    ..
                },
                Command::MemorySpaces,
            ) if self.writable => Beside::Spaces {
                id: id.clone(),
                revision: *revision,
            },
            _ => return Ok(None),
        }))
    }

    /// The next request on a full notes page, with the text for its review.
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
                    ..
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
            (
                Page::Targets {
                    subject, targets, ..
                },
                Command::LinkTarget { index, source },
            ) if self.writable => {
                let (target, label) = chosen(targets, index)?.target()?;
                let topic = subject.topic().is_some();
                let edit = Edit::Link {
                    target,
                    source,
                    topic,
                };
                subject.preview(edit, label)
            }
            (
                Page::Targets {
                    subject: subject @ Subject::Topic { .. },
                    targets,
                    ..
                },
                Command::UnlinkTarget { index },
            ) if self.writable => {
                let (target, label) = chosen(targets, index)?.target()?;
                let link = LinkRef::Target { target };
                subject.preview(Edit::Unlink { link, topic: true }, label)
            }
            (
                Page::FullNote {
                    id,
                    revision,
                    editable: true,
                    links,
                    ..
                },
                Command::RemoveLink { index },
            ) if self.writable => {
                let link = chosen(links, index)?.clone().ok_or(Status::Denied)?;
                let number = index.saturating_add(1).to_string();
                ask(
                    id,
                    *revision,
                    Edit::Unlink { link, topic: false },
                    Some(number),
                )
            }
            (
                Page::FullNote {
                    id,
                    revision,
                    editable: true,
                    relations,
                    ..
                },
                Command::RemoveRelation { index },
            ) if self.writable => {
                let Some(LinkTarget::Note { id: other }) = chosen(relations, index)? else {
                    return Err(Status::Denied);
                };
                let link = LinkRef::Target {
                    target: LinkTarget::Note { id: other.clone() },
                };
                ask(
                    id,
                    *revision,
                    Edit::Unlink { link, topic: false },
                    Some(other.clone()),
                )
            }
            (
                Page::FullNote {
                    id,
                    revision,
                    editable: true,
                    lost: true,
                    ..
                },
                Command::RemoveWithdrawnNote,
            ) if self.writable => {
                let link = LinkRef::Withdrawn { link: None };
                ask(id, *revision, Edit::Unlink { link, topic: false }, None)
            }
            (
                Page::Spaces {
                    id,
                    revision,
                    spaces,
                },
                Command::RememberNote { index, fact },
            ) if self.writable => {
                let space = chosen(spaces, index)?.clone();
                ask(id, *revision, Edit::Remember { space, fact }, None)
            }
            (
                Page::FullNote {
                    id,
                    revision,
                    editable: true,
                    archived: false,
                    ..
                },
                Command::MakeTask { objective },
            ) if self.writable => ask(id, *revision, Edit::Task { objective }, None),
            (Page::Choice(pending), Command::ChooseSchedules { choice }) if self.writable => {
                let mut pending = pending.clone();
                pending.change.schedules = Some(choice.into());
                Ok(pending.preview())
            }
            // New content may affect the schedules differently, so an earlier
            // choice does not carry over.
            (
                Page::Choice(pending)
                | Page::Change {
                    pending,
                    unfinished: false,
                    ..
                },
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
                    ..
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
                | Command::Delete
                | Command::Topics
                | Command::LinkTargets { .. }
                | Command::TopicTargets { .. }
                | Command::OpenTarget { .. }
                | Command::LinkTarget { .. }
                | Command::UnlinkTarget { .. }
                | Command::RemoveLink { .. }
                | Command::RemoveRelation { .. }
                | Command::RemoveWithdrawnNote
                | Command::MemorySpaces
                | Command::RememberNote { .. }
                | Command::MakeTask { .. },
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
                | Command::SaveRun { .. }
                | Command::Topics
                | Command::LinkTargets { .. }
                | Command::TopicTargets { .. }
                | Command::OpenTarget { .. }
                | Command::LinkTarget { .. }
                | Command::UnlinkTarget { .. }
                | Command::RemoveLink { .. }
                | Command::RemoveRelation { .. }
                | Command::RemoveWithdrawnNote
                | Command::MemorySpaces
                | Command::RememberNote { .. }
                | Command::MakeTask { .. },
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

/// The result of this run still counts.
#[cfg(feature = "onion")]
fn measured(row: &AssistantRunRow) -> bool {
    matches!(
        row.outcome,
        AssistantRunOutcome::Measured {
            evidence: AssistantEvidenceState::Available,
            ..
        }
    )
}

/// The run that this row can still keep as a note.
#[cfg(feature = "onion")]
fn saveable(row: &AssistantRunRow, writable: bool) -> Option<WorkId> {
    (writable && measured(row) && row.saved_note.is_none()).then(|| row.work.clone())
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
fn run_choices(schedule: &str, rows: Vec<AssistantRunRow>) -> Vec<Choice> {
    rows.into_iter()
        .filter(measured)
        .map(|row| Choice {
            label: schedule.to_owned(),
            detail: Some(row.completed_at.to_string()),
            pick: Pick::Target(LinkTarget::Evidence {
                schedule: schedule.to_owned(),
                run: row.work,
            }),
        })
        .collect()
}

/// Neither the open note itself nor a setup receipt is a target.
#[cfg(feature = "onion")]
fn note_choices(rows: Vec<AssistantNotebook2Row>, subject: &Subject) -> Vec<Choice> {
    rows.into_iter()
        .filter(|row| {
            !row.id.starts_with("setup-")
                && !matches!(subject, Subject::Note { id, .. } if *id == row.id)
        })
        .map(|row| Choice {
            label: row.id.clone(),
            detail: row.title,
            pick: Pick::Target(LinkTarget::Note { id: row.id }),
        })
        .collect()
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
            removable: false,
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
            removable: false,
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
impl Proof {
    /// An answer of another read can only shorten the page.
    fn limit(&mut self, checked_at: jiff::Timestamp, expires_at: jiff::Timestamp) {
        self.valid_for_millis = self
            .valid_for_millis
            .min(super::valid_interval(checked_at, expires_at));
    }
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
            if let Some(read) = saved.beside(&command, started)? {
                return self.choices(started, saved, read).await;
            }
            if saved.page.full() {
                let step = saved.notebook_action(command, started)?;
                let kept = kept(&step);
                let sharing = Some(saved.sharing);
                let reply = self
                    .notebook(started, saved.grant, sharing, step, Some(saved.valid_until))
                    .await;
                return match (reply, kept) {
                    (Err(status), Some(kept)) => self.held(started, &saved, kept, status),
                    (reply, _) => reply,
                };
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
        mut saved: Binding,
    ) -> Result<MobilePersonalUiaWorkbench, Status> {
        let Page::FullNote { id, .. } = &saved.page else {
            return Err(Status::RefreshRequired);
        };
        let id = id.clone();
        let mut proof = saved.proof(started)?;
        let request = AssistantNotebook2Request {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision: saved.grant,
            sharing_revision: Some(saved.sharing),
            action: NotebookAction::Relations { id: id.clone() },
        };
        request.validate().map_err(|_| Status::Denied)?;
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
                proof.limit(reply.checked_at, reply.expires_at);
                (true, rows, removed, more)
            }
            // An older host refuses this read as malformed. That says nothing
            // about the references.
            Err(Status::Unavailable | Status::Unsupported) => (false, Vec::new(), 0, false),
            Err(status) => return Err(status),
        };
        let own = own_links(&rows);
        let mut rows = rows
            .into_iter()
            .map(MobilePersonalUiaNoteRelation::from)
            .collect::<Vec<_>>();
        if let Page::FullNote {
            editable,
            relations,
            lost,
            ..
        } = &mut saved.page
        {
            for (row, link) in rows.iter_mut().zip(&own) {
                row.removable = saved.writable && *editable && link.is_some();
            }
            *lost = removed == 1;
            *relations = own;
        }
        let result = MobilePersonalUiaWorkbenchResult::Related {
            id,
            available,
            rows,
            removed,
            more,
        };
        self.publish(started, proof, result, Some(saved.page))
    }

    /// Show what can be chosen next. The notebook keeps its grant, sharing
    /// revision and rights, and its page does not last longer. A refusal is
    /// shown as such and leaves the subject usable.
    async fn choices(
        &self,
        started: Instant,
        saved: Binding,
        read: Beside,
    ) -> Result<MobilePersonalUiaWorkbench, Status> {
        use MobilePersonalUiaWorkbenchResult as View;
        let mut proof = saved.proof(started)?;
        let refused = |status: Status| {
            matches!(
                status,
                Status::Denied | Status::Unsupported | Status::Unavailable
            )
        };
        let (result, page) = match read {
            Beside::Topics { sharing, offset } => {
                match self.topic_rows(&saved, sharing, offset).await {
                    Ok(reply) => {
                        let AssistantTopicsResult::Topics { rows, next_offset } = reply.result
                        else {
                            return Err(Status::Unavailable);
                        };
                        proof.limit(reply.checked_at, reply.expires_at);
                        let shown = rows
                            .iter()
                            .map(|row| MobilePersonalUiaNoteTopic {
                                title: row.title.clone(),
                                revision: row.revision,
                                closed: row.state == AssistantTopicState::Closed,
                            })
                            .collect();
                        let topics = rows
                            .into_iter()
                            .map(|row| Subject::Topic {
                                id: row.id,
                                revision: row.revision,
                                title: row.title,
                            })
                            .collect();
                        (
                            View::Topics {
                                rows: shown,
                                more: next_offset.is_some(),
                                available: true,
                            },
                            Page::Topics {
                                sharing: reply.sharing_revision,
                                topics,
                                next: next_offset,
                            },
                        )
                    }
                    Err(status) if refused(status) => (
                        View::Topics {
                            rows: Vec::new(),
                            more: false,
                            available: false,
                        },
                        saved.page,
                    ),
                    Err(status) => return Err(status),
                }
            }
            Beside::Targets {
                subject,
                sharing,
                listing,
            } => {
                let kind = listing.kind();
                let topic = subject.topic().map(ToOwned::to_owned);
                match self.targets(&saved, sharing, listing, &subject).await {
                    Ok(found) => {
                        proof.limit(found.checked_at, found.expires_at);
                        (
                            View::Targets {
                                kind,
                                topic,
                                rows: found.targets.iter().map(Into::into).collect(),
                                more: found.next.is_some(),
                                available: true,
                            },
                            Page::Targets {
                                subject,
                                sharing: Some(found.sharing),
                                targets: found.targets,
                                next: found.next,
                            },
                        )
                    }
                    Err(status) if refused(status) => (
                        View::Targets {
                            kind,
                            topic,
                            rows: Vec::new(),
                            more: false,
                            available: false,
                        },
                        // Another kind can still be chosen for this subject.
                        Page::Targets {
                            subject,
                            sharing: None,
                            targets: Vec::new(),
                            next: None,
                        },
                    ),
                    Err(status) => return Err(status),
                }
            }
            Beside::Spaces { id, revision } => {
                match self
                    .memory(&saved, None, AssistantMemoryAction::Overview)
                    .await
                {
                    Ok(reply) => {
                        let AssistantMemoryResult::Overview { sources, .. } = reply.result else {
                            return Err(Status::Unavailable);
                        };
                        proof.limit(reply.checked_at, reply.expires_at);
                        let spaces = sources
                            .into_iter()
                            .filter(|source| source.writable && !source.project)
                            .map(|source| source.space)
                            .collect::<Vec<_>>();
                        (
                            View::Spaces {
                                rows: spaces.clone(),
                                available: true,
                            },
                            Page::Spaces {
                                id,
                                revision,
                                spaces,
                            },
                        )
                    }
                    Err(status) if refused(status) => (
                        View::Spaces {
                            rows: Vec::new(),
                            available: false,
                        },
                        saved.page,
                    ),
                    Err(status) => return Err(status),
                }
            }
        };
        self.publish(started, proof, result, Some(page))
    }

    async fn topic_rows(
        &self,
        saved: &Binding,
        sharing_revision: Option<NonZeroU64>,
        offset: u16,
    ) -> Result<AssistantTopicsReply, Status> {
        let request = AssistantTopicsRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision: saved.grant,
            sharing_revision,
            // A closed topic accepts no change.
            action: AssistantTopicsAction::Page {
                offset,
                closed: false,
            },
        };
        request.validate().map_err(|_| Status::Denied)?;
        self.exchange_topics(request, (false, Some(saved.valid_until)))
            .await
    }

    async fn memory(
        &self,
        saved: &Binding,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantMemoryAction,
    ) -> Result<AssistantMemoryReply, Status> {
        let request = AssistantMemoryRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision: saved.grant,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let (reply, _) = self
            .exchange_memory(request, (false, Some(saved.valid_until)))
            .await?;
        Ok(reply)
    }

    /// Read one page of targets that this device sees in its other views.
    async fn targets(
        &self,
        saved: &Binding,
        sharing: Option<NonZeroU64>,
        listing: Listing,
        subject: &Subject,
    ) -> Result<Found, Status> {
        let until = Some(saved.valid_until);
        match listing {
            Listing::Notes { query, offset } => {
                let request = AssistantNotebook2Request {
                    instance: self.reader.expected.clone(),
                    definition: self.definition.clone(),
                    config_revision: self.config_revision,
                    grant_revision: saved.grant,
                    // Notes are the notebook itself.
                    sharing_revision: Some(saved.sharing),
                    action: NotebookAction::List {
                        query: query.clone(),
                        archived: false,
                        offset,
                    },
                };
                request.validate().map_err(|_| Status::Denied)?;
                let reply = self.exchange_notebook2(request, (false, until)).await?;
                let NotebookOutcome::Notes { rows, next_offset } = reply.result else {
                    return Err(Status::Unavailable);
                };
                if reply.writable != saved.writable {
                    return Err(Status::RefreshRequired);
                }
                Ok(Found {
                    sharing: reply.sharing_revision,
                    checked_at: reply.checked_at,
                    expires_at: reply.expires_at,
                    targets: note_choices(rows, subject),
                    next: next_offset.map(|offset| Listing::Notes { query, offset }),
                })
            }
            Listing::Facts { query, offset } => {
                let action = AssistantMemoryAction::Search {
                    query: query.clone(),
                    offset,
                };
                let reply = self.memory(saved, sharing, action).await?;
                let AssistantMemoryResult::Records { rows, next_offset } = reply.result else {
                    return Err(Status::Unavailable);
                };
                let targets = rows
                    .into_iter()
                    // A fact of a project is only shown here, not kept here.
                    .filter(|row| !row.project)
                    .map(|row| Choice {
                        label: row.fact.clone(),
                        detail: Some(row.space.clone()),
                        pick: Pick::Target(LinkTarget::Memory {
                            space: row.space,
                            fact: row.fact,
                        }),
                    })
                    .collect();
                Ok(Found {
                    sharing: reply.sharing_revision,
                    checked_at: reply.checked_at,
                    expires_at: reply.expires_at,
                    targets,
                    next: next_offset.map(|offset| Listing::Facts { query, offset }),
                })
            }
            Listing::Goal | Listing::Tasks { .. } => {
                let (goals, offset) = match listing {
                    Listing::Tasks { offset } => (false, offset),
                    _ => (true, 0),
                };
                let request = AssistantPlanningRequest {
                    instance: self.reader.expected.clone(),
                    definition: self.definition.clone(),
                    config_revision: self.config_revision,
                    grant_revision: saved.grant,
                    sharing_revision: sharing,
                    action: AssistantPlanningAction::Inspect { offset },
                };
                request.validate().map_err(|_| Status::Denied)?;
                let reply = self.exchange_planning(request, (false, until)).await?;
                let AssistantPlanningResult::View {
                    goal,
                    tasks,
                    next_offset,
                    ..
                } = reply.result
                else {
                    return Err(Status::Unavailable);
                };
                let plain = |label, target| Choice {
                    label,
                    detail: None,
                    pick: Pick::Target(target),
                };
                let (targets, next) = if goals {
                    let goal = goal
                        .into_iter()
                        .map(|row| plain(row.statement, LinkTarget::Goal { id: row.id }))
                        .collect();
                    (goal, None)
                } else {
                    let tasks = tasks
                        .into_iter()
                        .map(|row| plain(row.objective, LinkTarget::Task { id: row.id }))
                        .collect();
                    (tasks, next_offset.map(|offset| Listing::Tasks { offset }))
                };
                Ok(Found {
                    sharing: reply.sharing_revision,
                    checked_at: reply.checked_at,
                    expires_at: reply.expires_at,
                    targets,
                    next,
                })
            }
            Listing::Schedules { offset } => {
                let action = RunsAction::Page { offset };
                let reply = self.runs_step(saved.grant, sharing, action, until).await?;
                let RunsOutcome::Schedules { rows, next_offset } = reply.result else {
                    return Err(Status::Unavailable);
                };
                let targets = rows
                    .into_iter()
                    .filter(|row| row.runs > 0)
                    .map(|row| Choice {
                        label: row.id.clone(),
                        detail: None,
                        pick: Pick::Schedule(row.id),
                    })
                    .collect();
                Ok(Found {
                    sharing: reply.sharing_revision,
                    checked_at: reply.checked_at,
                    expires_at: reply.expires_at,
                    targets,
                    next: next_offset.map(|offset| Listing::Schedules { offset }),
                })
            }
            Listing::Runs { schedule, after } => {
                let action = RunsAction::Runs { schedule, after };
                let reply = self.runs_step(saved.grant, sharing, action, until).await?;
                let RunsOutcome::Runs {
                    schedule,
                    rows,
                    next,
                } = reply.result
                else {
                    return Err(Status::Unavailable);
                };
                Ok(Found {
                    sharing: reply.sharing_revision,
                    checked_at: reply.checked_at,
                    expires_at: reply.expires_at,
                    targets: run_choices(&schedule, rows),
                    next: next.map(|after| Listing::Runs {
                        schedule,
                        after: Some(after),
                    }),
                })
            }
        }
    }

    /// A failed link, fact or task edit says what its failure means. After an
    /// uncertain confirmation the identical one stays possible until the same
    /// deadline, and nothing else does.
    fn held(
        &self,
        started: Instant,
        saved: &Binding,
        (pending, confirmed): Kept,
        status: Status,
    ) -> Result<MobilePersonalUiaWorkbench, Status> {
        // A repeat that never left the phone does not settle the first try.
        let status = match (&saved.page, status) {
            (
                Page::Change {
                    unfinished: true, ..
                },
                Status::Unavailable | Status::Unsupported | Status::RefreshRequired,
            ) => Status::Unconfirmed,
            (_, status) => status,
        };
        let reason = hold(&pending.change.edit, confirmed.is_some(), status)?;
        let result = MobilePersonalUiaWorkbenchResult::ChangeHeld {
            id: pending.change.id.clone(),
            revision: pending.change.expected,
            change: pending.view()?,
            reason,
        };
        let page = confirmed.map(|(review, review_until)| Page::Change {
            pending,
            review,
            review_until,
            unfinished: true,
        });
        self.publish(started, saved.proof(started)?, result, page)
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
                let refs = removals(&links);
                let removable = proof.writable && note.editable;
                let links = links
                    .into_iter()
                    .zip(&refs)
                    .map(|(link, known)| MobilePersonalUiaNoteLink {
                        removable: removable && known.is_some(),
                        ..link.into()
                    })
                    .collect();
                let page = Page::FullNote {
                    id: note.id.clone(),
                    revision: note.revision,
                    editable: note.editable,
                    archived: note.archived,
                    links: refs,
                    relations: Vec::new(),
                    lost: false,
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
                        links,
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
                        unfinished: false,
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
                NotebookAction::Preview { change } | NotebookAction::Apply { change, .. },
            ) if linking(&change.edit) => {
                let pending = Pending { change, item };
                (
                    View::ChangeHeld {
                        id,
                        revision: pending.change.expected,
                        change: pending.view()?,
                        reason: MobilePersonalUiaNoteHold::Protected,
                    },
                    None,
                )
            }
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
            let uncertain = matches!(
                result,
                View::Saved { .. }
                    | View::RunSaved { .. }
                    | View::ChangeHeld {
                        reason: MobilePersonalUiaNoteHold::Unfinished,
                        ..
                    }
            );
            return Err(if uncertain {
                Status::Unconfirmed
            } else {
                Status::RefreshRequired
            });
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
            archived: false,
            items: vec!["passport".into(), "ticket".into()],
            links: vec![
                Some(LinkRef::Row {
                    link: AssistantNoteLinkKind::Job,
                    target: HANDLE.into(),
                }),
                None,
            ],
            relations: vec![Some(LinkTarget::Note { id: "hotel".into() }), None],
            lost: true,
        }
    }

    const HANDLE: &str = "00aa11bb22cc33dd";

    fn choice(label: &str, detail: Option<&str>, target: LinkTarget) -> Choice {
        Choice {
            label: label.into(),
            detail: detail.map(Into::into),
            pick: Pick::Target(target),
        }
    }

    fn topic() -> Subject {
        Subject::Topic {
            id: "fares".into(),
            revision: 5,
            title: "Train fares".into(),
        }
    }

    fn note() -> Subject {
        Subject::Note {
            id: "trip".into(),
            revision: 17,
        }
    }

    fn listed(subject: Subject) -> Page {
        let fact = LinkTarget::Memory {
            space: "private".into(),
            fact: "seat".into(),
        };
        Page::Targets {
            subject,
            sharing: NonZeroU64::new(9),
            targets: vec![
                choice("seat", Some("private"), fact),
                choice(
                    "Arrive on time",
                    None,
                    LinkTarget::Goal { id: HANDLE.into() },
                ),
                Choice {
                    label: "watch".into(),
                    detail: None,
                    pick: Pick::Schedule("watch".into()),
                },
            ],
            next: Some(Listing::Facts {
                query: "se".into(),
                offset: 16,
            }),
        }
    }

    fn spaces() -> Page {
        Page::Spaces {
            id: "trip".into(),
            revision: 17,
            spaces: vec!["private".into(), "travel".into()],
        }
    }

    fn asked(edit: Edit, item: Option<&str>) -> Pending {
        Pending {
            change: AssistantNotebook2Change {
                id: "trip".into(),
                expected: 17,
                edit,
                schedules: None,
            },
            item: item.map(Into::into),
        }
    }

    fn remember(fact: &str) -> Edit {
        Edit::Remember {
            space: "private".into(),
            fact: fact.into(),
        }
    }

    fn proposed(pending: Pending) -> Page {
        Page::Change {
            pending,
            review: "cd".repeat(32),
            review_until: jiff::Timestamp::UNIX_EPOCH,
            unfinished: false,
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
            Command::LinkTargets {
                kind: MobilePersonalUiaNoteTargetKind::Note,
                query: String::new(),
            },
            Command::TopicTargets {
                index: 0,
                kind: MobilePersonalUiaNoteTargetKind::Note,
                query: String::new(),
            },
            Command::OpenTarget { index: 0 },
            Command::LinkTarget {
                index: 0,
                source: false,
            },
            Command::UnlinkTarget { index: 0 },
            Command::RemoveLink { index: 0 },
            Command::RemoveRelation { index: 0 },
            Command::RemoveWithdrawnNote,
            Command::MemorySpaces,
            Command::RememberNote {
                index: 0,
                fact: "seat".into(),
            },
            Command::MakeTask { objective: None },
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
                assert!(matches!(locked.beside(&command, now), Ok(None)));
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
            listed(note()),
            spaces(),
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
                assert!(matches!(first.beside(&command, now), Ok(None)));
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

    #[test]
    fn a_link_names_only_a_listed_target() {
        let now = Instant::now();
        let link = |index, source| Command::LinkTarget { index, source };
        let page = review(listed(note()), true);
        assert!(matches!(
            page.notebook_action(link(0, true), now),
            Ok((NotebookAction::Preview { change }, Some(label)))
                if label == "seat · private" && change.id == "trip" && change.expected == 17
                    && change.schedules.is_none()
                    && matches!(&change.edit, Edit::Link {
                        target: LinkTarget::Memory { space, fact },
                        source: true,
                        topic: false,
                    } if space == "private" && fact == "seat")
        ));
        // A goal is no source of a text, and a schedule is no target.
        assert!(matches!(
            page.notebook_action(link(1, true), now),
            Err(Status::Denied)
        ));
        assert!(page.notebook_action(link(1, false), now).is_ok());
        assert!(matches!(
            page.notebook_action(link(2, false), now),
            Err(Status::Denied)
        ));
        assert!(matches!(
            page.notebook_action(link(3, false), now),
            Err(Status::RefreshRequired)
        ));
        assert!(matches!(
            page.notebook_action(Command::UnlinkTarget { index: 0 }, now),
            Err(Status::Denied)
        ));
        assert!(matches!(
            review(listed(note()), false).notebook_action(link(0, false), now),
            Err(Status::Denied)
        ));
    }

    #[test]
    fn a_topic_change_names_the_topic_and_never_a_source_or_schedules() {
        let now = Instant::now();
        let page = review(listed(topic()), true);
        assert!(matches!(
            page.notebook_action(Command::LinkTarget { index: 0, source: false }, now),
            Ok((NotebookAction::Preview { change }, Some(_)))
                if change.id == "fares" && change.expected == 5 && change.schedules.is_none()
                    && matches!(change.edit, Edit::Link { source: false, topic: true, .. })
        ));
        assert!(matches!(
            page.notebook_action(
                Command::LinkTarget {
                    index: 0,
                    source: true
                },
                now
            ),
            Err(Status::Denied)
        ));
        assert!(matches!(
            page.notebook_action(Command::UnlinkTarget { index: 1 }, now),
            Ok((NotebookAction::Preview { change }, Some(label)))
                if label == "Arrive on time" && change.id == "fares"
                    && matches!(&change.edit, Edit::Unlink {
                        link: LinkRef::Target { target: LinkTarget::Goal { id } },
                        topic: true,
                    } if id == HANDLE)
        ));
    }

    #[test]
    fn a_read_of_targets_starts_without_a_sharing_revision_and_keeps_its_own() {
        let now = Instant::now();
        let targets = || Command::LinkTargets {
            kind: MobilePersonalUiaNoteTargetKind::Task,
            query: String::new(),
        };
        for page in [opened(true), listed(note()), listed(topic())] {
            let is_topic = matches!(
                page,
                Page::Targets {
                    subject: Subject::Topic { .. },
                    ..
                }
            );
            assert!(matches!(
                review(page, true).beside(&targets(), now),
                Ok(Some(Beside::Targets {
                    subject,
                    sharing: None,
                    listing: Listing::Tasks { offset: 0 },
                })) if subject.topic().is_some() == is_topic
            ));
        }
        let page = review(listed(note()), true);
        assert!(matches!(
            page.beside(&Command::Next, now),
            Ok(Some(Beside::Targets {
                sharing: Some(sharing),
                listing: Listing::Facts { query, offset: 16 },
                ..
            })) if sharing.get() == 9 && query == "se"
        ));
        assert!(matches!(
            page.beside(&Command::OpenTarget { index: 2 }, now),
            Ok(Some(Beside::Targets {
                sharing: Some(_),
                listing: Listing::Runs { schedule, after: None },
                ..
            })) if schedule == "watch"
        ));
        assert!(matches!(
            page.beside(&Command::OpenTarget { index: 0 }, now),
            Err(Status::Denied)
        ));
        assert!(matches!(
            page.beside(&targets(), page.valid_until),
            Err(Status::RefreshRequired)
        ));
        let topics = review(
            Page::Topics {
                sharing: NonZeroU64::MIN,
                topics: vec![topic()],
                next: None,
            },
            true,
        );
        let pick = |index| Command::TopicTargets {
            index,
            kind: MobilePersonalUiaNoteTargetKind::Run,
            query: String::new(),
        };
        assert!(matches!(
            topics.beside(&pick(0), now),
            Ok(Some(Beside::Targets {
                subject: Subject::Topic { id, revision: 5, .. },
                sharing: None,
                listing: Listing::Schedules { offset: 0 },
            })) if id == "fares"
        ));
        assert!(matches!(
            topics.beside(&pick(1), now),
            Err(Status::RefreshRequired)
        ));
        assert!(matches!(
            review(listing(), true).beside(&Command::Topics, now),
            Ok(Some(Beside::Topics {
                sharing: None,
                offset: 0
            }))
        ));
        assert!(matches!(
            review(listing(), false).beside(&Command::Topics, now),
            Ok(None)
        ));
    }

    #[test]
    fn a_link_is_removable_only_if_the_list_proves_that_it_is_the_only_match() {
        use AssistantNoteLinkKind as Kind;
        let link = |kind, target: Option<&str>| AssistantNoteLink {
            kind,
            target: target.map(Into::into),
            revision: None,
            current_revision: None,
            state: match target {
                Some(_) => AssistantNoteLinkState::Current,
                None => AssistantNoteLinkState::Withdrawn,
            },
        };
        let found = removals(&[
            link(Kind::Job, Some(HANDLE)),
            link(Kind::Memory, None),
            link(Kind::Task, None),
            link(Kind::Memory, None),
        ]);
        assert!(
            matches!(&found[0], Some(LinkRef::Row { link: Kind::Job, target }) if target == HANDLE)
        );
        assert!(found[1].is_none() && found[3].is_none());
        assert!(matches!(
            found[2],
            Some(LinkRef::Withdrawn {
                link: Some(Kind::Task)
            })
        ));

        let relation = |kind, incoming| AssistantNoteRelation {
            kind,
            id: "hotel".into(),
            incoming,
            state: AssistantNoteLinkState::Current,
        };
        let own = own_links(&[
            relation(AssistantNoteRelationKind::Note, false),
            relation(AssistantNoteRelationKind::Note, true),
            relation(AssistantNoteRelationKind::Topic, true),
        ]);
        assert!(matches!(&own[0], Some(LinkTarget::Note { id }) if id == "hotel"));
        assert!(own[1].is_none() && own[2].is_none());
    }

    #[test]
    fn a_shown_link_is_removed_by_its_position() {
        let now = Instant::now();
        let page = review(opened(true), true);
        assert!(matches!(
            page.notebook_action(Command::RemoveLink { index: 0 }, now),
            Ok((NotebookAction::Preview { change }, Some(number)))
                if number == "1" && change.expected == 17
                    && matches!(&change.edit, Edit::Unlink {
                        link: LinkRef::Row { target, .. },
                        topic: false,
                    } if target == HANDLE)
        ));
        assert!(matches!(
            page.notebook_action(Command::RemoveRelation { index: 0 }, now),
            Ok((NotebookAction::Preview { change }, Some(label)))
                if label == "hotel" && matches!(&change.edit, Edit::Unlink {
                    link: LinkRef::Target { target: LinkTarget::Note { id } },
                    topic: false,
                } if id == "hotel")
        ));
        assert!(matches!(
            page.notebook_action(Command::RemoveWithdrawnNote, now),
            Ok((NotebookAction::Preview { change }, None))
                if change.edit == (Edit::Unlink {
                    link: LinkRef::Withdrawn { link: None },
                    topic: false,
                })
        ));
        for command in [
            Command::RemoveLink { index: 1 },
            Command::RemoveRelation { index: 1 },
        ] {
            assert!(matches!(
                page.notebook_action(command, now),
                Err(Status::Denied)
            ));
        }
        let mut kept = opened(true);
        if let Page::FullNote { lost, .. } = &mut kept {
            *lost = false;
        }
        assert!(matches!(
            review(kept, true).notebook_action(Command::RemoveWithdrawnNote, now),
            Err(Status::Denied)
        ));
    }

    #[test]
    fn an_archived_note_becomes_neither_a_fact_nor_a_task() {
        let now = Instant::now();
        let task = |objective: Option<&str>| Command::MakeTask {
            objective: objective.map(Into::into),
        };
        let page = review(opened(true), true);
        assert!(matches!(
            page.beside(&Command::MemorySpaces, now),
            Ok(Some(Beside::Spaces { id, revision: 17 })) if id == "trip"
        ));
        assert!(matches!(
            page.notebook_action(task(Some("Book the train")), now),
            Ok((NotebookAction::Preview { change }, None)) if change.expected == 17
                && matches!(&change.edit, Edit::Task { objective: Some(text) }
                    if text == "Book the train")
        ));
        assert!(page.notebook_action(task(None), now).is_ok());
        for bad in ["", "two\nlines", &"a".repeat(513)] {
            assert!(matches!(
                page.notebook_action(task(Some(bad)), now),
                Err(Status::Denied)
            ));
        }
        let mut old = opened(true);
        if let Page::FullNote { archived, .. } = &mut old {
            *archived = true;
        }
        let old = review(old, true);
        assert!(matches!(old.beside(&Command::MemorySpaces, now), Ok(None)));
        for command in [Command::MemorySpaces, task(None)] {
            assert!(matches!(
                old.notebook_action(command, now),
                Err(Status::Denied)
            ));
        }

        let save = |index, fact: &str| Command::RememberNote {
            index,
            fact: fact.into(),
        };
        let page = review(spaces(), true);
        assert!(matches!(
            page.notebook_action(save(1, "seat-2"), now),
            Ok((NotebookAction::Preview { change }, None))
                if matches!(&change.edit, Edit::Remember { space, fact }
                    if space == "travel" && fact == "seat-2")
        ));
        for bad in ["", "-seat", "Seat", "two words", &"a".repeat(61)] {
            assert!(matches!(
                page.notebook_action(save(0, bad), now),
                Err(Status::Denied)
            ));
        }
        assert!(matches!(
            page.notebook_action(save(2, "seat"), now),
            Err(Status::RefreshRequired)
        ));
    }

    #[test]
    fn a_failed_confirmation_of_a_fact_or_task_is_never_a_refusal() {
        use MobilePersonalUiaNoteHold as Hold;
        let task = Edit::Task { objective: None };
        let unlink = Edit::Unlink {
            link: LinkRef::Withdrawn { link: None },
            topic: false,
        };
        for edit in [&remember("seat"), &task, &unlink] {
            for status in [Status::Unavailable, Status::Unsupported, Status::Denied] {
                assert_eq!(hold(edit, false, status), Ok(Hold::Unavailable));
            }
            assert_eq!(hold(edit, false, Status::Busy), Err(Status::Busy));
            assert_eq!(hold(edit, true, Status::Revoked), Err(Status::Unconfirmed));
        }
        for status in [Status::Unconfirmed, Status::Denied, Status::Busy] {
            assert_eq!(hold(&remember("seat"), true, status), Ok(Hold::Unfinished));
            assert_eq!(hold(&task, true, status), Ok(Hold::Unfinished));
            assert_eq!(hold(&unlink, true, status), Err(Status::Unconfirmed));
            // The older edits keep their answers.
            for applying in [false, true] {
                assert_eq!(
                    hold(&Edit::Pin { pinned: true }, applying, status),
                    Err(status)
                );
            }
        }
    }

    #[test]
    fn an_unfinished_fact_accepts_only_the_identical_confirmation()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = Instant::now();
        let first = review(proposed(asked(remember("seat"), None)), true)
            .notebook_action(Command::ApplyChange, now)
            .map_err(|_| "apply")?;
        let (pending, confirmed) = kept(&first).ok_or("kept")?;
        let (token, review_until) = confirmed.ok_or("confirmed")?;
        let page = review(
            Page::Change {
                pending,
                review: token,
                review_until,
                unfinished: true,
            },
            true,
        );
        let again = page
            .notebook_action(Command::ApplyChange, now)
            .map_err(|_| "again")?;
        assert!(again == first);
        for command in full_edits() {
            if !matches!(command, Command::ApplyChange) {
                assert!(matches!(page.beside(&command, now), Ok(None)));
                assert!(matches!(
                    page.notebook_action(command, now),
                    Err(Status::Denied)
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn the_review_of_a_link_shows_names_and_never_a_handle() {
        use MobilePersonalUiaNoteChange as View;
        use MobilePersonalUiaNoteTargetKind as Kind;
        let goal = || LinkTarget::Goal { id: HANDLE.into() };
        let link = Edit::Link {
            target: goal(),
            source: false,
            topic: false,
        };
        assert!(asked(link.clone(), None).view().is_err());
        assert!(matches!(
            asked(link, Some("Arrive on time")).view(),
            Ok(View::Link { kind: Kind::Goal, label, source: false, topic: false })
                if label == "Arrive on time"
        ));
        let unlink = |link| Edit::Unlink { link, topic: false };
        assert!(matches!(
            asked(unlink(LinkRef::Target { target: goal() }), Some("Arrive on time")).view(),
            Ok(View::Unlink { kind: Some(Kind::Goal), label: Some(label), listed: false, .. })
                if label == "Arrive on time"
        ));
        let row = |link| LinkRef::Row {
            link,
            target: HANDLE.into(),
        };
        assert!(
            asked(unlink(row(AssistantNoteLinkKind::Job)), None)
                .view()
                .is_err()
        );
        assert!(matches!(
            asked(unlink(row(AssistantNoteLinkKind::Job)), Some("1")).view(),
            Ok(View::Unlink { kind: None, label: Some(number), listed: true, .. })
                if number == "1"
        ));
        assert!(matches!(
            asked(unlink(row(AssistantNoteLinkKind::Evidence)), Some("2")).view(),
            Ok(View::Unlink {
                kind: Some(Kind::Run),
                listed: true,
                ..
            })
        ));
        assert!(matches!(
            asked(unlink(LinkRef::Withdrawn { link: None }), None).view(),
            Ok(View::Unlink {
                kind: Some(Kind::Note),
                label: None,
                listed: false,
                ..
            })
        ));
        assert!(matches!(
            asked(remember("seat"), None).view(),
            Ok(View::Remember { space, fact }) if space == "private" && fact == "seat"
        ));
        assert!(matches!(
            asked(Edit::Task { objective: None }, None).view(),
            Ok(View::Task { objective: None })
        ));
    }

    #[test]
    fn only_a_counting_run_can_be_a_target() -> Result<(), Box<dyn std::error::Error>> {
        let row = |work: &str, evidence| -> Result<_, Box<dyn std::error::Error>> {
            Ok(AssistantRunRow {
                work: WorkId::try_from_str(work)?,
                due_at: jiff::Timestamp::UNIX_EPOCH,
                completed_at: jiff::Timestamp::UNIX_EPOCH,
                outcome: match evidence {
                    Some(evidence) => AssistantRunOutcome::Measured {
                        url: "https://example.org/news".into(),
                        observed_at: jiff::Timestamp::UNIX_EPOCH,
                        change: AssistantRunChange::Baseline,
                        compared_with: None,
                        digest: harw_types::ContentDigest::of(b"page"),
                        evidence,
                        excerpt: None,
                    },
                    None => AssistantRunOutcome::Unavailable {
                        gap: AssistantRunGap::Timeout,
                    },
                },
                report: None,
                saved_note: Some("run-1".into()),
            })
        };
        let choices = run_choices(
            "watch",
            vec![
                row("work:3", Some(AssistantEvidenceState::Available))?,
                row("work:2", Some(AssistantEvidenceState::Withdrawn))?,
                row("work:1", None)?,
            ],
        );
        assert_eq!(choices.len(), 1);
        assert!(matches!(
            choices[0].target(),
            Ok((LinkTarget::Evidence { schedule, run }, label))
                if schedule == "watch" && run.as_str() == "work:3" && label.starts_with("watch · ")
        ));
        Ok(())
    }
}
