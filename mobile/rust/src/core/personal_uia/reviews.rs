//! Foreground Owner reviews. The protocols have separate one-use
//! connections and grants. Android can name a row by position on a single
//! page. It never supplies policy versions, review tokens or existing IDs.
use super::{MobilePersonalUiaSettingsStatus as Status, MobilePersonalUiaVisit};
use std::sync::Arc;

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
    PreviewTask {
        index: u32,
        replacement: Option<String>,
    },
    ConfirmPlan,
    Memory,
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
    reader: std::sync::Weak<super::PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: std::sync::Mutex<Option<network::Authority>>,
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

#[uniffi::export]
impl MobilePersonalUiaVisit {
    pub async fn owner_review(
        &self,
        command: MobilePersonalUiaOwnerCommand,
        reviewed: Option<Arc<MobilePersonalUiaOwnerReview>>,
    ) -> MobilePersonalUiaOwnerPage {
        #[cfg(feature = "onion")]
        let status = match self.review_owner_request(command, reviewed).await {
            Ok(page) => return page,
            Err(status) => status,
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
}
