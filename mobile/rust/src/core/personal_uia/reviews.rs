//! Foreground Owner reviews. The protocols have separate one-use
//! connections and grants. Android can name a row by position on a single
//! page. It never supplies policy versions, review tokens or existing IDs.
#[cfg(feature = "onion")]
use super::PersonalUiaReader;
use super::{MobilePersonalUiaSettingsStatus as Status, MobilePersonalUiaVisit};
#[cfg(feature = "onion")]
use harw_protocol::uia::AssistantMemoryRow;
#[cfg(all(feature = "onion", feature = "local-host"))]
use harw_protocol::uia::DefinitionRef;
#[cfg(feature = "onion")]
use harwness_sdk::{AssistantRecallSelection, MAX_ASSISTANT_RECALL_FACTS};
use std::sync::Arc;
#[cfg(feature = "onion")]
use std::{
    num::NonZeroU64,
    sync::{Mutex, MutexGuard, PoisonError, Weak},
    time::Instant,
};

#[cfg(feature = "onion")]
mod network;

#[derive(uniffi::Enum)]
pub enum MobilePersonalUiaOwnerCommand {
    Suggest {
        selector: String,
    },
    SaveSuggestion,
    Learning,
    Decide {
        index: u32,
        accept: bool,
    },
    Planning,
    PreviewGoal {
        replacement: Option<String>,
    },
    /// The own draft goal of this device. Reads only.
    GoalDraft,
    /// Changes the shown goal or draft. `ConfirmPlan` confirms it.
    PreviewGoalEdit {
        goal: MobileGoalInput,
    },
    /// A new draft goal. `ConfirmPlan` creates it.
    PreviewGoalCreate {
        goal: MobileGoalInput,
    },
    /// Shows both goals. `ConfirmPlan` then makes the draft the current one.
    PreviewGoalActivate,
    PreviewTask {
        index: u32,
        replacement: Option<String>,
    },
    ConfirmPlan,
    Memory,
    /// Preview the selected AI and destination from a current memory overview.
    PreviewMemoryRescan,
    /// Start only the exact rescan that the host previewed.
    RescanMemory,
    /// Read the outcome of the pending rescan without starting it again.
    MemoryRescanStatus,
    /// Preview the optional broader pass; never falls back to the quick pass.
    PreviewBroadMemoryRescan,
    BroadRescanMemory,
    BroadMemoryRescanStatus,
    /// Cancel only the exact pending broader pass that was reviewed.
    CancelBroadMemoryRescan,
    Search {
        query: String,
    },
    Get {
        index: u32,
    },
    Create {
        source: u32,
        fact: String,
        text: String,
    },
    Update {
        index: u32,
        text: String,
    },
    Forget {
        index: u32,
    },
    Revoke {
        index: u32,
        right: MobileMemoryRight,
    },
    Select {
        read: Vec<u32>,
        write: Option<u32>,
    },
    Next,
    Outreach,
    PreviewWatch,
    PreviewQuiet {
        index: u32,
        from_minute: u16,
        until_minute: u16,
    },
    PreviewWithdraw {
        index: u32,
    },
    PreviewPause {
        hours: u16,
    },
    PreviewStop,
    ConfirmOutreach,
    Scheduling,
    ReminderNotes {
        query: String,
    },
    PreviewReminder {
        index: u32,
        id: String,
        due_at: String,
        time_zone: String,
        expires_at: String,
    },
    PreviewSchedulePause {
        index: u32,
    },
    PreviewScheduleCancel {
        index: u32,
    },
    PreviewSnooze {
        index: u32,
        due_at: String,
    },
    ConfirmSchedule,
    /// One step of the schedule editor. Only `Confirm` writes.
    Automation {
        step: MobileAutomationStep,
    },
    SharedMemory,
    OpenShared {
        space: u32,
    },
    CreateShared {
        space: String,
    },
    PreviewSharedGrant {
        space: u32,
        recipient: u32,
        right: MobileSharedMemoryRight,
        purpose: MobileSharedMemoryPurpose,
        /// None lasts until the owner withdraws the grant.
        days: Option<u16>,
    },
    ConfirmSharedGrant,
    WithdrawShared {
        grant: u32,
    },
    /// What the current conversation may use. Reads only.
    MemoryProfile,
    /// Pins the current conversation. No other conversation changes.
    SelectMemoryProfile {
        choice: MobileMemoryProfileChoice,
    },
    /// Rights on the private spaces and entries. Reads only.
    MemoryGrants,
    /// Exact terms of one right. Positions are those of the shown list.
    PreviewMemoryGrant {
        index: u32,
        right: MobileMemoryGrantRight,
        /// None is this device, which gets a right until it is withdrawn.
        device: Option<u32>,
        /// None lasts until withdrawn. Only another device can have an end.
        days: Option<u16>,
        /// Exactly for `DeviceInference`, which only this device can get.
        #[uniffi(default = None)]
        processor: Option<MobileMemoryReleaseProcessor>,
    },
    /// Approves exactly the shown preview.
    ConfirmMemoryGrant {
        /// Whether the owner agreed that the text goes to the shown model.
        acknowledged: bool,
    },
    /// For `DeviceInference` the position is that of the shown releases.
    WithdrawMemoryGrant {
        index: u32,
        right: MobileMemoryGrantRight,
    },
    /// Learning, retention and review of the private spaces. Reads only.
    MemorySettings,
    /// What new settings would remove. The position is that of the shown list.
    PreviewMemorySettings {
        space: u32,
        learning: MobileMemoryLearning,
        /// None keeps every entry until the owner deletes it.
        retain_days: Option<u16>,
        /// None never reminds.
        review_days: Option<u16>,
    },
    /// Stores exactly the shown preview.
    ConfirmMemorySettings,
}

/// Never more than the device's selection allows. Positions are those of
/// the shown sources.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileMemoryProfileChoice {
    FollowSelection,
    /// Only a smaller part of what the conversation uses now.
    Only {
        read: Vec<u32>,
        write: bool,
    },
    NoMemory,
}

#[derive(uniffi::Record)]
pub struct MobileOutreachContact {
    pub reference: String,
    pub time_zone: String,
    pub from_minute: u16,
    pub until_minute: u16,
    pub expires_at: String,
}

#[derive(uniffi::Enum)]
pub enum MobileOutreachChange {
    Watch {
        enabled: bool,
    },
    QuietHours {
        contact: MobileOutreachContact,
        from_minute: u16,
        until_minute: u16,
    },
    Withdraw {
        contact: MobileOutreachContact,
    },
    Pause {
        until: String,
    },
    Stop,
}

#[derive(uniffi::Record)]
pub struct MobileReviewedSchedule {
    pub row: super::MobilePersonalUiaSchedule,
    pub busy: bool,
    pub can_pause: bool,
    pub can_cancel: bool,
    pub can_snooze: bool,
}

#[derive(uniffi::Enum)]
pub enum MobileScheduleChange {
    Remind {
        id: String,
        note: String,
        note_revision: u64,
        due_at: String,
        time_zone: String,
        expires_at: String,
        message: String,
    },
    Pause {
        row: super::MobilePersonalUiaSchedule,
    },
    Cancel {
        row: super::MobilePersonalUiaSchedule,
    },
    Snooze {
        row: super::MobilePersonalUiaSchedule,
        due_at: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWeekday {
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAutomationRule {
    Daily,
    Weekdays {
        days: Vec<MobileWeekday>,
    },
    /// A shorter month uses its last day.
    MonthDay {
        day: u8,
    },
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAutomationEnd {
    /// Last local date, inclusive.
    Until {
        date: String,
    },
    Count {
        runs: u16,
    },
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAutomationTiming {
    Once {
        due_at: String,
        time_zone: String,
        expires_at: String,
    },
    Interval {
        first_due: String,
        time_zone: String,
        seconds: u32,
        max_runs: u16,
        expires_at: String,
    },
    Calendar {
        time_zone: String,
        rule: MobileAutomationRule,
        wall_minute: u16,
        end: MobileAutomationEnd,
        jitter_seconds: u32,
        starts_at: String,
        expires_at: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAutomationKind {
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
pub enum MobileAutomationStatus {
    Scheduled,
    Paused,
    Cancelled,
    Finished,
    Expired,
    SourceChanged,
    SourceForgotten,
    Revoked,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileAutomationSource {
    pub note: String,
    pub revision: u64,
}

/// None means that the host did not report a value. It is never zero or no.
#[derive(Clone, uniffi::Record)]
pub struct MobileAutomationRow {
    pub id: String,
    pub revision: u64,
    pub kind: MobileAutomationKind,
    pub status: MobileAutomationStatus,
    pub timing: MobileAutomationTiming,
    pub next_due: Option<String>,
    pub runs: u16,
    pub last_run_at: Option<String>,
    pub last_change: Option<bool>,
    pub skipped: Option<u32>,
    pub source: Option<MobileAutomationSource>,
    pub url: Option<String>,
    pub term: Option<String>,
    pub notify_changes: Option<bool>,
    pub busy: bool,
    pub can_edit: bool,
    pub can_resume: bool,
    /// Websites that a topic research may only read after an answer.
    #[uniffi(default = [])]
    pub pending_websites: Vec<String>,
    /// Whether to offer one extra run now. The host decides.
    #[uniffi(default = false)]
    pub can_run: bool,
}

/// Exact network use that the owner approves with a research change.
#[derive(Clone, uniffi::Record)]
pub struct MobileAutomationResearch {
    pub url: String,
    /// None for calendar times.
    pub interval_seconds: Option<u32>,
    pub daily_requests: u16,
    pub daily_limit: u16,
    pub ends_at: String,
}

/// Rows are named only by their position on the current page.
#[derive(uniffi::Enum)]
pub enum MobileAutomationStep {
    Open,
    /// Without a row the note is for a new schedule.
    Notes {
        query: String,
        row: Option<u32>,
    },
    CreateReminder {
        index: u32,
        id: String,
        timing: MobileAutomationTiming,
    },
    CreateResearch {
        index: u32,
        id: String,
        url: String,
        term: String,
        timing: MobileAutomationTiming,
        notify_changes: bool,
    },
    UseNote {
        index: u32,
    },
    /// None leaves a part unchanged.
    Edit {
        index: u32,
        timing: Option<MobileAutomationTiming>,
        url: Option<String>,
        term: Option<String>,
        notify_changes: Option<bool>,
    },
    Resume {
        index: u32,
        expires_at: Option<String>,
    },
    /// Allow or refuse one website of `pending_websites`.
    DecideWebsite {
        index: u32,
        host: String,
        allow: bool,
    },
    /// Request one extra run. The regular date stays.
    RunNow {
        index: u32,
    },
    Confirm,
}

#[derive(uniffi::Enum)]
pub enum MobileAutomationChange {
    CreateReminder {
        id: String,
        source: MobileAutomationSource,
        timing: MobileAutomationTiming,
    },
    CreateResearch {
        id: String,
        source: MobileAutomationSource,
        url: String,
        term: String,
        timing: MobileAutomationTiming,
        notify_changes: bool,
    },
    Edit {
        row: Box<MobileAutomationRow>,
        timing: Option<MobileAutomationTiming>,
        source: Option<MobileAutomationSource>,
        url: Option<String>,
        term: Option<String>,
        notify_changes: Option<bool>,
    },
    Resume {
        row: Box<MobileAutomationRow>,
        expires_at: Option<String>,
    },
    DecideWebsite {
        row: Box<MobileAutomationRow>,
        host: String,
        allow: bool,
    },
    RunNow {
        row: Box<MobileAutomationRow>,
    },
}

/// Why an extra run has no result. Only Unconfirmed keeps the identical
/// confirmation open.
#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileRunNowState {
    Unavailable,
    Protected,
    Unconfirmed,
}

#[derive(uniffi::Enum)]
pub enum MobileAutomationView {
    Schedules {
        rows: Vec<MobileAutomationRow>,
        more: bool,
        reminders: bool,
        research: bool,
        checked_at: String,
        expires_at: String,
    },
    Notes {
        notes: Vec<super::MobilePersonalUiaNote>,
        more: bool,
        target: Option<Box<MobileAutomationRow>>,
        reminders: bool,
        research: bool,
        checked_at: String,
        expires_at: String,
    },
    Review {
        change: Box<MobileAutomationChange>,
        next: Vec<String>,
        message: Option<String>,
        research: Option<MobileAutomationResearch>,
    },
    Applied {
        row: Box<MobileAutomationRow>,
        replay: bool,
    },
    RunNow {
        schedule: String,
        state: MobileRunNowState,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileLearningScope {
    Instance,
    Converse,
    Explain,
    ExploreIdea,
    Draft,
    Plan,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileLearningValue {
    Concise,
    Detailed,
    Conversational,
    Formal,
    Music,
    Science,
    Literature,
    Art,
}

#[derive(uniffi::Record)]
pub struct MobileLearningProposal {
    pub style: bool,
    pub scope: MobileLearningScope,
    pub value: MobileLearningValue,
    pub prior: Option<MobileLearningValue>,
    pub correction: bool,
}

#[derive(Clone, uniffi::Record)]
pub struct MobilePlanningItem {
    pub alias: String,
    pub revision: u64,
    pub text: String,
    pub status: String,
    pub editable: bool,
    pub blockable: bool,
    /// Only for goals. None means not reported, never that nothing is set.
    #[uniffi(default = None)]
    pub details: Option<MobileGoalDetails>,
}

/// Orders nothing by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileGoalPriority {
    Low,
    Normal,
    High,
}

/// What a goal says beside its text. None of it starts, blocks or finishes
/// anything.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileGoalDetails {
    /// None means that the owner set none.
    pub priority: Option<MobileGoalPriority>,
    /// None means that the owner set none.
    pub due_at: Option<String>,
    /// The first ones of `criteria_total`.
    pub criteria: Vec<String>,
    pub criteria_total: u16,
    /// IDs of other goals. Their state is not known here.
    pub depends_on: Vec<String>,
    /// Whether priority and due date can change.
    pub can_edit: bool,
    pub can_edit_criteria: bool,
    pub can_edit_dependencies: bool,
}

/// The complete goal as the owner wants it. Rust sends only the parts that
/// differ from the shown goal, but always the whole priority and due date.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileGoalInput {
    pub statement: String,
    pub priority: Option<MobileGoalPriority>,
    pub due_at: Option<String>,
    pub criteria: Vec<String>,
    pub depends_on: Vec<String>,
}

/// Where the own draft goal of this device stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileGoalDraftState {
    /// The server does not know goal drafts. Never the same as `Empty`.
    Unsupported,
    /// This release does not include goals.
    NotReleased,
    /// None was created yet.
    Empty,
    Open,
    /// The last draft became the current goal.
    Activated,
    /// An interrupted write that only the local owner can settle.
    Unclear,
}

#[derive(uniffi::Record)]
pub struct MobilePlanningSummary {
    pub alias: String,
    pub revision: u64,
    pub statement: String,
    pub total: u16,
    pub completed: u16,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileMemoryRight {
    Read,
    Inference,
    Outreach,
}

#[derive(Clone, Copy, uniffi::Record)]
pub struct MobileMemoryAccess {
    pub view: bool,
    pub save: bool,
    pub forget: bool,
    pub select: bool,
    pub revoke: bool,
    /// This exact connection acknowledged memory shared between assistants.
    #[uniffi(default = false)]
    pub share: bool,
    /// This device can see and change the settings of the private spaces.
    #[uniffi(default = false)]
    pub settings: bool,
    /// This exact connection acknowledged the use of one entry by a model on
    /// this phone.
    #[uniffi(default = false)]
    pub release: bool,
    /// This exact host negotiated owner-confirmed chat review.
    #[uniffi(default = false)]
    pub rescan: bool,
    /// This exact host also negotiated the optional broader chat review.
    #[uniffi(default = false)]
    pub broad_rescan: bool,
}

/// How new entries reach a private space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileMemoryLearning {
    Off,
    /// Proposals wait for the owner.
    Manual,
    /// Proposals are kept without asking again.
    ApprovedAutomatic,
}

#[derive(Clone, uniffi::Record)]
pub struct MobileMemorySettingsRow {
    pub space: String,
    pub shared: bool,
    pub learning: MobileMemoryLearning,
    pub retain_days: Option<u16>,
    pub review_days: Option<u16>,
    /// 0 as long as the owner never set anything here.
    pub revision: u64,
    /// All entries due for review, also those this device may not read.
    pub review_due: u32,
    /// Some of them by name.
    pub review: Vec<String>,
}

#[derive(Clone, uniffi::Record)]
pub struct MobileMemorySource {
    pub space: String,
    pub project: bool,
    pub shared: bool,
    pub online: bool,
    pub writable: bool,
    pub read_position: Option<u32>,
    pub selected_write: bool,
}

#[derive(Clone, uniffi::Record)]
pub struct MobileMemoryRow {
    pub space: String,
    pub project: bool,
    pub fact: String,
    pub revision: u64,
    pub updated: String,
    pub can_save: bool,
    pub inference: bool,
    pub outreach: bool,
    pub read_revision: u64,
    pub inference_revision: Option<u64>,
    pub outreach_revision: Option<u64>,
}

/// Right of a device. Only `Write` covers a whole space.
#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileMemoryGrantRight {
    Read,
    Inference,
    Outreach,
    Write,
    /// Use in the chats that run on this device, by one processor.
    DeviceInference,
}

/// Where a chat on this phone processes a released entry.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileMemoryReleaseProcessor {
    OnDevice,
    Remote {
        provider: String,
        model: String,
        /// `scheme://host[:port]`.
        origin: String,
        /// Opaque binding of the exact model and destination.
        binding: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileMemoryGrantState {
    Active,
    Expired,
    /// The entry or a right below it changed.
    Ended,
    ModelChanged,
}

#[derive(Clone, uniffi::Record)]
pub struct MobileMemoryHeldRight {
    pub right: MobileMemoryGrantRight,
    pub state: MobileMemoryGrantState,
    pub revision: u64,
    /// None lasts until the owner withdraws it.
    pub expires_at: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// Use of one entry by one processor of the chats on this device.
#[derive(Clone, uniffi::Record)]
pub struct MobileMemoryReleaseRow {
    pub space: String,
    pub fact: String,
    /// The approved revision. The entry can have a newer one by now.
    pub entry_revision: u64,
    pub project: bool,
    pub processor: MobileMemoryReleaseProcessor,
    /// Revision of this right.
    pub revision: u64,
    /// None lasts until the owner withdraws it.
    pub expires_at: Option<String>,
    pub state: MobileMemoryGrantState,
}

#[derive(Clone, uniffi::Record)]
pub struct MobileMemoryReleases {
    /// False if the server did not answer. The rows are then unknown.
    pub loaded: bool,
    /// Whether this device may approve such a use at all.
    pub can_release: bool,
    pub rows: Vec<MobileMemoryReleaseRow>,
    /// The earlier pages listed every row, so none here means nothing.
    #[uniffi(default = false)]
    pub continued: bool,
}

/// A space with its write right, or one entry with the other rights.
#[derive(Clone, uniffi::Record)]
pub struct MobileMemoryGrantRow {
    pub space: String,
    pub fact: Option<String>,
    pub revision: Option<u64>,
    /// Whether this device selected the space. A right works only then.
    pub selected: bool,
    pub held: Vec<MobileMemoryHeldRight>,
    /// Rights that this device can ask for itself now.
    pub available: Vec<MobileMemoryGrantRight>,
    /// Rights that ended with an edit. They need a new confirmation.
    pub renew: Vec<MobileMemoryGrantRight>,
}

/// A right for another device that waits for the confirmation on the host.
#[derive(Clone, uniffi::Record)]
pub struct MobileMemoryGrantProposal {
    pub space: String,
    pub fact: Option<String>,
    pub right: MobileMemoryGrantRight,
    pub device: String,
    pub expires_at: Option<String>,
    pub valid_until: String,
}

/// Neither right implies the other.
#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileSharedMemoryRight {
    Read,
    Write,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileSharedMemoryPurpose {
    Conversation,
    Lessons,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileSharedMemoryState {
    Active,
    Expired,
    Paused,
    Unavailable,
    ModelChanged,
}

#[derive(Clone, uniffi::Record)]
pub struct MobileSharedMemorySpace {
    pub space: String,
    pub records: u32,
    pub readers: u32,
    pub writers: u32,
}

#[derive(Clone, uniffi::Record)]
pub struct MobileSharedMemoryRecipient {
    pub instance: String,
    pub active: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
}

#[derive(Clone, uniffi::Record)]
pub struct MobileSharedMemoryGrant {
    pub instance: String,
    pub right: MobileSharedMemoryRight,
    pub purpose: MobileSharedMemoryPurpose,
    pub revision: u64,
    pub expires_at: Option<String>,
    pub state: MobileSharedMemoryState,
    pub provider: Option<String>,
    pub model: Option<String>,
}

#[derive(Clone, uniffi::Record)]
pub struct MobileSharedMemoryRecord {
    pub fact: String,
    pub revision: u64,
    pub updated: String,
    pub author: String,
    pub purpose: MobileSharedMemoryPurpose,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileMemoryProfileScope {
    FollowsDevice,
    Narrowed,
    NoMemory,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileMemoryPreset {
    CloudPersonal,
    LocalShared,
    LocalIndependent,
    StrictOffline,
    Temporary,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileMemorySourceKind {
    Personal,
    Shared,
    Project,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileMemorySourceResidence {
    Host,
    Device,
    Remote,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileMemoryTranscriptResidence {
    Host,
    Device,
    Transient,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileMemoryDisclosure {
    None,
    PerApproval,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileMemoryRetention {
    /// Not the same as no limit.
    Unknown,
    UntilDeleted,
    Days {
        days: u16,
    },
}

#[derive(Clone, uniffi::Record)]
pub struct MobileMemoryProfileSource {
    pub space: String,
    pub kind: MobileMemorySourceKind,
    pub residence: MobileMemorySourceResidence,
    pub online: bool,
    pub writable: bool,
    /// None if the host does not know.
    pub locked: Option<bool>,
    pub verified_at: Option<String>,
    /// Used by this conversation, after the pin.
    pub read: bool,
    pub write: bool,
}

#[derive(Clone, uniffi::Record)]
pub struct MobileMemoryProcessor {
    pub provider: String,
    pub model: String,
    /// Whether text leaves the host. None if the host does not know.
    pub remote: Option<bool>,
}

/// Memory of one hosted conversation. Unknown values stay None. Spaces
/// shared between assistants are not part of it.
#[derive(Clone, uniffi::Record)]
pub struct MobileMemoryProfile {
    pub partial: bool,
    pub can_change: bool,
    pub revision: u64,
    pub selection_revision: u64,
    pub pinned: bool,
    pub scope: MobileMemoryProfileScope,
    pub preset: MobileMemoryPreset,
    pub automatic_recall: bool,
    pub automatic_recall_available: bool,
    pub sources: Vec<MobileMemoryProfileSource>,
    pub runtime_node: String,
    pub processor: Option<MobileMemoryProcessor>,
    pub transcript: MobileMemoryTranscriptResidence,
    pub transcript_synced: bool,
    pub disclosure: MobileMemoryDisclosure,
    pub retention: MobileMemoryRetention,
    pub capture: Option<bool>,
}

#[derive(uniffi::Enum)]
pub enum MobilePersonalUiaOwnerResult {
    Suggestion {
        id: String,
        text: String,
    },
    NoteSaved {
        id: String,
        revision: u64,
        current_revision: u64,
        replay: bool,
    },
    Outreach {
        policy_revision: u64,
        enabled: bool,
        paused_until: Option<String>,
        checked_at: String,
        watching: bool,
        can_watch: bool,
        writable: bool,
        unread: Option<u32>,
        contacts: Vec<MobileOutreachContact>,
    },
    OutreachReview {
        policy_revision: u64,
        change: MobileOutreachChange,
    },
    Schedules {
        rows: Vec<MobileReviewedSchedule>,
        more: bool,
        writable: bool,
        checked_at: String,
        expires_at: String,
        /// Why the schedule editor did not open. None if it was not tried.
        #[uniffi(default = None)]
        editor: Option<Status>,
    },
    ReminderNotes {
        notes: Vec<super::MobilePersonalUiaNote>,
        more: bool,
        notebook_revision: u64,
        checked_at: String,
        expires_at: String,
    },
    ScheduleReview {
        change: MobileScheduleChange,
    },
    Scheduled {
        row: super::MobilePersonalUiaSchedule,
    },
    Automation {
        view: Box<MobileAutomationView>,
    },
    Proposals {
        persona_revision: u64,
        rows: Vec<MobileLearningProposal>,
    },
    Learned {
        persona_revision: u64,
        changed: bool,
        accepted: bool,
    },
    Plan {
        goal: Option<MobilePlanningItem>,
        plan: Option<MobilePlanningSummary>,
        tasks: Vec<MobilePlanningItem>,
        more: bool,
    },
    Preview {
        target: MobilePlanningItem,
        goal: bool,
        replacement: Option<String>,
    },
    GoalPreview {
        /// The goal as it was shown. None for a new draft.
        former: Option<Box<MobilePlanningItem>>,
        goal: MobileGoalInput,
        /// Whether this changes the current goal and not the draft.
        current: bool,
    },
    GoalDraft {
        state: MobileGoalDraftState,
        draft: Option<Box<MobilePlanningItem>>,
        /// The released current goal. None also means that the project has one
        /// that is not released.
        current: Option<Box<MobilePlanningItem>>,
        can_create: bool,
        can_activate: bool,
    },
    GoalActivation {
        /// The draft, which becomes the current goal.
        goal: Box<MobilePlanningItem>,
        /// None only if the project has no current goal.
        replaces: Option<Box<MobilePlanningItem>>,
    },
    GoalActivated {
        revision: u64,
    },
    Sources {
        partial: bool,
        access: MobileMemoryAccess,
        revision: u64,
        sources: Vec<MobileMemorySource>,
    },
    Records {
        partial: bool,
        access: MobileMemoryAccess,
        rows: Vec<MobileMemoryRow>,
        more: bool,
    },
    Record {
        access: MobileMemoryAccess,
        row: MobileMemoryRow,
        text: String,
    },
    SharedMemory {
        revision: u64,
        spaces: Vec<MobileSharedMemorySpace>,
        recipients: Vec<MobileSharedMemoryRecipient>,
    },
    SharedSpace {
        space: MobileSharedMemorySpace,
        grants: Vec<MobileSharedMemoryGrant>,
        records: Vec<MobileSharedMemoryRecord>,
    },
    SharedPreview {
        space: String,
        instance: String,
        right: MobileSharedMemoryRight,
        purpose: MobileSharedMemoryPurpose,
        expires_at: Option<String>,
        provider: Option<String>,
        model: Option<String>,
        records: Vec<MobileSharedMemoryRecord>,
        /// Revision of the grant that this one would replace.
        replaces: Option<u64>,
    },
    MemoryProfile {
        access: MobileMemoryAccess,
        profile: Box<MobileMemoryProfile>,
    },
    MemoryGrants {
        access: MobileMemoryAccess,
        /// Whether the operator lets this device grant rights at all.
        can_grant: bool,
        rows: Vec<MobileMemoryGrantRow>,
        /// Other Owner devices of the same user.
        devices: Vec<String>,
        proposals: Vec<MobileMemoryGrantProposal>,
        more: bool,
        /// None if the server does not offer the use in chats on this phone.
        #[uniffi(default = None)]
        releases: Option<MobileMemoryReleases>,
    },
    MemoryGrantPreview {
        space: String,
        fact: Option<String>,
        right: MobileMemoryGrantRight,
        /// None is this device. Another one gets only a proposal.
        device: Option<String>,
        expires_at: Option<String>,
        /// Model that the text goes to. None for reading and writing.
        provider: Option<String>,
        model: Option<String>,
        shared: bool,
        /// Revision of the right that this one would replace.
        replaces: Option<u64>,
        /// Only for `DeviceInference`.
        #[uniffi(default = None)]
        processor: Option<MobileMemoryReleaseProcessor>,
    },
    MemoryRescanPreview {
        space: String,
        provider: String,
        model: String,
        origin: Option<String>,
    },
    MemoryRescanPending,
    MemoryRescanned {
        scanned: u32,
        skipped: u32,
        added: u32,
        existing: u32,
        limited: bool,
    },
    BroadMemoryRescanPreview {
        space: String,
        provider: String,
        model: String,
        origin: Option<String>,
    },
    BroadMemoryRescanPending {
        completed: u32,
        pages: u32,
    },
    BroadMemoryRescanned {
        scanned: u32,
        skipped: u32,
        added: u32,
        existing: u32,
        limited: bool,
        completed: u32,
        pages: u32,
        cancelled: bool,
    },
    MemorySettings {
        access: MobileMemoryAccess,
        rows: Vec<MobileMemorySettingsRow>,
    },
    MemorySettingsPreview {
        space: String,
        learning: MobileMemoryLearning,
        retain_days: Option<u16>,
        review_days: Option<u16>,
        /// Current revision that the change replaces.
        revision: u64,
        /// Entries removed at once, with everything derived from them.
        removes: u32,
    },
    Applied {
        revision: u64,
        replay: bool,
    },
    Conflict {
        current_revision: Option<u64>,
    },
    Protected,
}

#[derive(uniffi::Object)]
pub struct MobilePersonalUiaOwnerReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<network::Authority>>,
    /// For the release of one entry, which outlives this visit.
    #[cfg(all(feature = "onion", feature = "local-host"))]
    definition: DefinitionRef,
    #[cfg(all(feature = "onion", feature = "local-host"))]
    config_revision: NonZeroU64,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaOwnerPage {
    pub status: Status,
    pub grant_revision: Option<u64>,
    pub sharing_revision: Option<u64>,
    pub valid_for_millis: u64,
    pub result: Option<MobilePersonalUiaOwnerResult>,
    pub review: Option<Arc<MobilePersonalUiaOwnerReview>>,
}

/// The host can still refuse the answer after it stored a memory profile, a
/// right or settings, so such a refusal leaves the outcome open. A choice that this
/// device refused itself reads the same: the owner loads the page again
/// either way.
#[cfg(feature = "onion")]
fn refused(status: Status, pins: bool) -> Status {
    match status {
        Status::Denied if pins => Status::Unconfirmed,
        status => status,
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    pub async fn owner_review(
        &self,
        command: MobilePersonalUiaOwnerCommand,
        reviewed: Option<Arc<MobilePersonalUiaOwnerReview>>,
    ) -> MobilePersonalUiaOwnerPage {
        #[cfg(feature = "onion")]
        let status = {
            let pins = matches!(
                command,
                MobilePersonalUiaOwnerCommand::SelectMemoryProfile { .. }
                    | MobilePersonalUiaOwnerCommand::ConfirmMemoryGrant { .. }
                    | MobilePersonalUiaOwnerCommand::WithdrawMemoryGrant { .. }
                    | MobilePersonalUiaOwnerCommand::RescanMemory
                    | MobilePersonalUiaOwnerCommand::BroadRescanMemory
                    | MobilePersonalUiaOwnerCommand::CancelBroadMemoryRescan
                    | MobilePersonalUiaOwnerCommand::ConfirmMemorySettings
            );
            match self.review_owner_request(command, reviewed).await {
                Ok(page) => return page,
                Err(status) => refused(status, pins),
            }
        };
        #[cfg(not(feature = "onion"))]
        let status = {
            let _ = (command, reviewed);
            Status::Unsupported
        };
        MobilePersonalUiaOwnerPage {
            status,
            grant_revision: None,
            sharing_revision: None,
            valid_for_millis: 0,
            result: None,
            review: None,
        }
    }

    /// Always empty. Only the owner attaches an entry, for one message.
    pub fn memory_picks(&self) -> Arc<MobileMemoryPicks> {
        Arc::new(MobileMemoryPicks {
            #[cfg(feature = "onion")]
            reader: Arc::downgrade(&self.reader),
            #[cfg(feature = "onion")]
            held: Mutex::new(Vec::new()),
        })
    }
}

/// One entry the owner attached to the next message. Display only.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileMemoryPick {
    pub space: String,
    pub fact: String,
    pub revision: u64,
    /// False once its page ended or the entry changed. The owner must
    /// choose it again.
    pub current: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileMemoryPickStatus {
    Added,
    NotApproved,
    Full,
    RefreshRequired,
}

/// A sent message with the entries its directive named. Display only.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileMemoryMessage {
    pub entries: Vec<String>,
    pub text: String,
}

/// Entries for the next message of one visit. Android names a row of a
/// reviewed page or a position here. It never supplies a selector.
#[derive(uniffi::Object)]
pub struct MobileMemoryPicks {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    held: Mutex<Vec<Pick>>,
}

/// A row as the owner saw it, with the policy and the end of its page.
#[cfg(feature = "onion")]
struct Pick {
    row: AssistantMemoryRow,
    grant: NonZeroU64,
    sharing: NonZeroU64,
    until: Instant,
    stale: bool,
}

#[cfg(feature = "onion")]
impl Pick {
    fn current(&self, now: Instant) -> bool {
        !self.stale && now < self.until
    }

    fn names(&self, row: &AssistantMemoryRow) -> bool {
        self.row.space == row.space && self.row.fact == row.fact
    }

    fn policy(&self, grant: NonZeroU64, sharing: NonZeroU64) -> bool {
        self.grant == grant && self.sharing == sharing
    }
}

#[cfg(feature = "onion")]
fn attach(held: &mut Vec<Pick>, pick: Pick) -> MobileMemoryPickStatus {
    for other in held.iter_mut() {
        other.stale |= !other.policy(pick.grant, pick.sharing);
    }
    if let Some(same) = held.iter_mut().find(|other| other.names(&pick.row)) {
        *same = pick;
    } else if held.len() >= MAX_ASSISTANT_RECALL_FACTS {
        // Entries to choose again count too. Only the owner removes them.
        return MobileMemoryPickStatus::Full;
    } else {
        held.push(pick);
    }
    MobileMemoryPickStatus::Added
}

/// A page is only a search result. An entry it does not list stays as it is.
#[cfg(feature = "onion")]
fn compare(held: &mut [Pick], grant: NonZeroU64, sharing: NonZeroU64, rows: &[AssistantMemoryRow]) {
    for pick in held {
        let changed = rows
            .iter()
            .any(|row| pick.names(row) && !AssistantRecallSelection::unchanged(&pick.row, row));
        pick.stale |= changed || !pick.policy(grant, sharing);
    }
}

/// The complete message or none. The SDK refuses an empty selection, a text
/// with its own directive and a message over the submit limit. No entry is
/// dropped to make it fit.
#[cfg(feature = "onion")]
fn recall_message(held: &[Pick], text: &str) -> Option<String> {
    let mut selection = AssistantRecallSelection::default();
    for pick in held {
        selection.add(&pick.row).ok()?;
    }
    selection.compose(text).ok()
}

#[cfg(feature = "onion")]
impl MobileMemoryPicks {
    fn held(&self) -> MutexGuard<'_, Vec<Pick>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn visit_current(&self) -> bool {
        self.reader.upgrade().is_some_and(|reader| reader.current())
    }
}

#[uniffi::export]
impl MobileMemoryPicks {
    pub fn rows(&self) -> Vec<MobileMemoryPick> {
        #[cfg(feature = "onion")]
        {
            let visit = self.visit_current();
            let now = Instant::now();
            self.held()
                .iter()
                .map(|pick| MobileMemoryPick {
                    space: pick.row.space.clone(),
                    fact: pick.row.fact.clone(),
                    revision: pick.row.revision,
                    current: visit && pick.current(now),
                })
                .collect()
        }
        #[cfg(not(feature = "onion"))]
        {
            Vec::new()
        }
    }

    pub fn remove(&self, index: u32) {
        #[cfg(feature = "onion")]
        {
            let mut held = self.held();
            if (index as usize) < held.len() {
                held.remove(index as usize);
            }
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = index;
        }
    }

    pub fn clear(&self) {
        #[cfg(feature = "onion")]
        self.held().clear();
    }

    /// The owner sees every entry again and has to choose it once more.
    pub fn expire(&self) {
        #[cfg(feature = "onion")]
        {
            for pick in self.held().iter_mut() {
                pick.stale = true;
            }
        }
    }

    /// The exact message to submit. None if one entry is no longer current.
    pub fn compose(&self, text: String) -> Option<String> {
        let text = zeroize::Zeroizing::new(text);
        #[cfg(feature = "onion")]
        {
            if !self.visit_current() {
                return None;
            }
            let now = Instant::now();
            let held = self.held();
            if !held.iter().all(|pick| pick.current(now)) {
                return None;
            }
            recall_message(&held, &text)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = text;
            None
        }
    }
}

#[uniffi::export]
impl MobilePersonalUiaOwnerReview {
    /// Attach one row of this page. The page stays usable, and nothing is
    /// sent or renewed.
    pub fn pick_memory(&self, picks: Arc<MobileMemoryPicks>, index: u32) -> MobileMemoryPickStatus {
        #[cfg(feature = "onion")]
        {
            if !self.reader.ptr_eq(&picks.reader) || !picks.visit_current() {
                return MobileMemoryPickStatus::RefreshRequired;
            }
            let Ok(page) = self.page.lock() else {
                return MobileMemoryPickStatus::RefreshRequired;
            };
            let Some(authority) = page.as_ref() else {
                return MobileMemoryPickStatus::RefreshRequired;
            };
            match authority.pick(index, Instant::now()) {
                Ok(pick) => attach(&mut picks.held(), pick),
                Err(status) => status,
            }
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (picks, index);
            MobileMemoryPickStatus::RefreshRequired
        }
    }

    /// Mark attached entries that this page shows as changed or withdrawn.
    pub fn check_memory(&self, picks: Arc<MobileMemoryPicks>) {
        #[cfg(feature = "onion")]
        {
            if !self.reader.ptr_eq(&picks.reader) || !picks.visit_current() {
                return;
            }
            let Ok(page) = self.page.lock() else {
                return;
            };
            if let Some((grant, sharing, rows)) = page
                .as_ref()
                .and_then(|authority| authority.memory_rows(Instant::now()))
            {
                compare(&mut picks.held(), grant, sharing, rows);
            }
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = picks;
        }
    }
}

/// Split a visible message of the owner into its entries and text. None if
/// it does not name any entry, or also asked for the persona: that message
/// stays visible as it is.
#[uniffi::export]
pub fn personal_memory_message(text: String) -> Option<MobileMemoryMessage> {
    #[cfg(feature = "onion")]
    {
        let message = AssistantRecallSelection::parse_prefix(&text)?;
        (!message.persona).then(|| MobileMemoryMessage {
            entries: message
                .facts
                .iter()
                .map(|(space, fact)| format!("{space}/{fact}"))
                .collect(),
            text: message.text.to_owned(),
        })
    }
    #[cfg(not(feature = "onion"))]
    {
        let _ = text;
        None
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use harw_protocol::uia::MAX_ASSISTANT_SUBMIT_TEXT_BYTES;
    use std::time::Duration;

    const POLICY: NonZeroU64 = NonZeroU64::MIN;

    fn row(space: &str, fact: &str) -> AssistantMemoryRow {
        AssistantMemoryRow {
            space: space.into(),
            fact: fact.into(),
            project: false,
            revision: 4,
            updated: jiff::Timestamp::UNIX_EPOCH,
            can_save: false,
            read_revision: 7,
            inference_revision: Some(8),
            outreach_revision: None,
            inference: true,
            outreach: false,
        }
    }

    fn pick(row: AssistantMemoryRow, until: Instant) -> Pick {
        Pick {
            row,
            grant: POLICY,
            sharing: POLICY,
            until,
            stale: false,
        }
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    #[test]
    fn a_refused_profile_choice_leaves_the_outcome_open() {
        assert_eq!(refused(Status::Denied, true), Status::Unconfirmed);
        assert_eq!(refused(Status::Denied, false), Status::Denied);
        assert_eq!(refused(Status::Busy, true), Status::Busy);
        assert_eq!(
            refused(Status::RefreshRequired, true),
            Status::RefreshRequired
        );
    }

    #[test]
    fn nothing_is_attached_before_the_owner_chooses() {
        let picks = MobileMemoryPicks {
            reader: Weak::new(),
            held: Mutex::new(Vec::new()),
        };
        assert!(picks.rows().is_empty());
        assert!(picks.compose("Question".into()).is_none());
        assert!(recall_message(&picks.held(), "Question").is_none());

        // An ended visit keeps the entry visible but never sends it.
        assert_eq!(
            attach(&mut picks.held(), pick(row("house", "food"), soon())),
            MobileMemoryPickStatus::Added
        );
        assert!(matches!(picks.rows().as_slice(), [row] if !row.current && row.revision == 4));
        assert!(picks.compose("Question".into()).is_none());
        picks.remove(1);
        assert_eq!(picks.rows().len(), 1);
        picks.remove(0);
        assert!(picks.rows().is_empty());
    }

    #[test]
    fn the_message_names_exactly_the_chosen_entries() {
        let until = soon();
        let held = [
            pick(row("house", "food"), until),
            pick(row("garden", "tools"), until),
        ];
        let message = recall_message(&held, "Question");
        assert_eq!(
            message.as_deref(),
            Some("/recall-spaces house:food,garden:tools Question")
        );
        let shown = message.and_then(personal_memory_message);
        assert!(shown.is_some_and(
            |shown| shown.entries == ["house/food", "garden/tools"] && shown.text == "Question"
        ));
        for text in [
            "Question",
            "/recall-spaces house:food",
            "/recall-spaces+persona house:food Question",
        ] {
            assert!(personal_memory_message(text.into()).is_none());
        }
        for text in ["/persona Question", " \n/recall food Question", " "] {
            assert!(recall_message(&held, text).is_none());
        }
    }

    #[test]
    fn the_byte_limit_counts_the_prefix() {
        let held = [pick(row("house", "food"), soon())];
        let prefix = "/recall-spaces house:food ".len();
        let fits = "a".repeat(MAX_ASSISTANT_SUBMIT_TEXT_BYTES - prefix);
        assert!(
            recall_message(&held, &fits)
                .is_some_and(|message| message.len() == MAX_ASSISTANT_SUBMIT_TEXT_BYTES)
        );
        assert!(recall_message(&held, &format!("{fits}a")).is_none());
    }

    #[test]
    fn a_ninth_entry_is_refused_and_choosing_again_renews_in_place() {
        let until = soon();
        let mut held = Vec::new();
        for index in 0..MAX_ASSISTANT_RECALL_FACTS {
            let next = pick(row("house", &format!("fact-{index}")), until);
            assert_eq!(attach(&mut held, next), MobileMemoryPickStatus::Added);
        }
        // An entry that needs a new choice still takes its place.
        held[2].stale = true;
        assert_eq!(
            attach(&mut held, pick(row("house", "ninth"), until)),
            MobileMemoryPickStatus::Full
        );
        assert!(held.iter().all(|pick| pick.row.fact != "ninth"));

        let mut newer = row("house", "fact-2");
        newer.revision = 5;
        assert_eq!(
            attach(&mut held, pick(newer, until)),
            MobileMemoryPickStatus::Added
        );
        assert_eq!(held.len(), MAX_ASSISTANT_RECALL_FACTS);
        assert!(held[2].current(Instant::now()));
        assert_eq!(held[2].row.revision, 5);
    }

    #[test]
    fn another_policy_or_a_passed_end_makes_an_entry_stale() {
        let until = soon();
        let other = NonZeroU64::MAX;
        for (grant, sharing) in [(other, POLICY), (POLICY, other)] {
            let mut held = vec![pick(row("house", "food"), until)];
            compare(&mut held, grant, sharing, &[]);
            assert!(!held[0].current(Instant::now()));

            let mut held = vec![pick(row("house", "food"), until)];
            let mut next = pick(row("garden", "tools"), until);
            (next.grant, next.sharing) = (grant, sharing);
            assert_eq!(attach(&mut held, next), MobileMemoryPickStatus::Added);
            assert!(held[0].stale && !held[1].stale);
        }
        assert!(!pick(row("house", "food"), until).current(until));
    }

    #[test]
    fn only_a_listed_change_makes_an_entry_stale() {
        let stale = |rows: &[AssistantMemoryRow]| {
            let mut held = vec![pick(row("house", "food"), soon())];
            compare(&mut held, POLICY, POLICY, rows);
            held[0].stale
        };
        assert!(!stale(&[]));
        assert!(!stale(&[row("house", "food"), row("garden", "tools")]));

        let mut other = row("garden", "food");
        other.revision = 5;
        assert!(!stale(&[other]));

        let mut edited = row("house", "food");
        edited.revision = 5;
        assert!(stale(&[edited]));
        let mut renewed = row("house", "food");
        renewed.inference_revision = Some(9);
        assert!(stale(&[renewed]));
        // Forgotten and created again under the same name.
        let mut replaced = row("house", "food");
        replaced.read_revision = 9;
        replaced.inference_revision = Some(10);
        assert!(stale(&[replaced]));
        let mut withdrawn = row("house", "food");
        withdrawn.inference = false;
        withdrawn.inference_revision = None;
        assert!(stale(&[withdrawn]));
    }
}
