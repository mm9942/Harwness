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
