//! What the assistant has learned, from what and since when. The owner reads
//! the state, previews one change and confirms exactly that preview. The app
//! names a row only by its position on one page and never supplies a revision,
//! a review token, a record reference or a request ID. It can narrow, correct
//! or forget. A new permission to learn is given only on the host. A lesson
//! can be copied to a shared space that the owner prepared before. The app
//! never names a note, a copy or its revision itself.

use super::super::{
    MobileLearningScope, MobilePersonalUiaSettingsStatus as Status, MobileSharedMemoryState,
};
use super::MobilePersonalUiaVisit;
use super::persona_editor::MobilePersonaLearnedValue;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaReader, valid_interval},
    harw_protocol::uia::{
        AssistantCapability, AssistantLearnedField, AssistantLearnedPreference,
        AssistantLearnedValue, AssistantLearningActivityReason, AssistantLearningActivityRow,
        AssistantLearningActivityState, AssistantLearningConfidence,
        AssistantLearningControlAction, AssistantLearningControlChange,
        AssistantLearningControlReply, AssistantLearningControlRequest,
        AssistantLearningControlResult, AssistantLearningCopyState, AssistantLearningDestination,
        AssistantLearningEvidence, AssistantLearningFieldRow, AssistantLearningMode,
        AssistantLearningNote, AssistantLearningNoteAssertion, AssistantLearningNoteSource,
        AssistantLearningNoteState, AssistantLearningPolicy, AssistantLearningReader,
        AssistantLearningRefusal, AssistantLearningSharedCopy, AssistantLearningSlot,
        AssistantLearningSlotRow, AssistantLearningSource, AssistantPermissionsRequest,
        AssistantSensitivity, AssistantThreadId,
    },
    harw_types::{ContentDigest, SessionId},
    jiff::{SignedDuration, Timestamp},
    std::{
        num::NonZeroU64,
        sync::{Mutex, Weak},
        time::{Duration, Instant},
    },
};

/// Longest display of one answer without a new read.
#[cfg(feature = "onion")]
const LEASE_MILLIS: u64 = 90_000;

/// Only the conversation right counts here. The host decides about the device,
/// and an older host is noticed only on the first read.
pub(super) fn available(visit: &MobilePersonalUiaVisit) -> bool {
    #[cfg(feature = "onion")]
    {
        visit
            .verified_presentation
            .capabilities
            .contains(&AssistantCapability::ReadConversation)
    }
    #[cfg(not(feature = "onion"))]
    {
        let _ = visit;
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileLearnedField {
    CommunicationStyle,
    Interests,
    SelfDescription,
    WorkingStyle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileLearningMode {
    /// Nothing is learned here.
    Manual,
    Propose,
    Automatic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileLearningSource {
    OwnerMessages,
    VerifiedWork,
}

/// `Unspecified` is unknown and never normal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileSensitivity {
    Unspecified,
    Normal,
    Sensitive,
}

/// Kind and time of the evidence, never its text.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileLearningEvidence {
    pub source: MobileLearningSource,
    /// None means that no time is recorded.
    pub observed_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileLearningPolicy {
    pub sources: Vec<MobileLearningSource>,
    pub interval_seconds: u32,
    /// Checks that are left.
    pub remaining: u16,
    pub expires_at: String,
    /// An expired policy permits nothing.
    pub expired: bool,
    pub allow_model: bool,
    /// This device may review its proposals.
    pub allow_remote_review: bool,
}

/// One active learned value.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileLearnedPreference {
    pub value: MobilePersonaLearnedValue,
    /// The owner said it directly.
    pub explicit: bool,
    /// None means that the source is not recorded.
    pub evidence: Option<MobileLearningEvidence>,
    pub sensitivity: MobileSensitivity,
    /// None means no known end.
    pub valid_until: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileLearningFieldRow {
    pub field: MobileLearnedField,
    /// The most that the installed definition permits, not a grant.
    pub ceiling: MobileLearningMode,
    /// The owner set this field, so no learned value applies.
    pub owner_set: bool,
    pub pinned: bool,
}

/// One independently controlled value. The commands name it by its position.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileLearningRow {
    pub field: MobileLearnedField,
    pub scope: MobileLearningScope,
    /// None means that the host reported a value without its mode.
    pub mode: Option<MobileLearningMode>,
    pub policy: Option<MobileLearningPolicy>,
    /// None means that no check is recorded.
    pub last_check: Option<String>,
    /// Not every message since the last check could be considered.
    pub incomplete: bool,
    pub learned: Option<MobileLearnedPreference>,
    /// `Limit` can follow. The host decides again.
    pub limitable: bool,
    /// `Correct` can follow. The host decides again.
    pub correctable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileLearningActivityState {
    Running,
    Completed,
    NoChange,
    Blocked,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileLearningActivityReason {
    Rejected,
    Inconclusive,
    ModelDeclined,
    ModelUnavailable,
    BudgetUsed,
    Expired,
    Pinned,
    NotRemembered,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileLearningActivityRow {
    pub field: MobileLearnedField,
    pub scope: MobileLearningScope,
    pub state: MobileLearningActivityState,
    pub reason: Option<MobileLearningActivityReason>,
    pub evidence: Option<MobileLearningEvidence>,
    /// None means that no time is recorded.
    pub checked_at: Option<String>,
    /// Persona revisions around the check. Only a completed one moves it.
    pub before: u64,
    pub after: u64,
    pub receipt: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileLearningRefusal {
    NotPermitted,
    OwnerSet,
    Pinned,
    Paused,
    OutsideTime,
    NotSupported,
    /// Only an active, confirmed and plain lesson can be shared.
    NotShareable,
    /// The conversation behind the lesson is excluded from learning.
    SourceExcluded,
    /// The assistant may not write lessons to that space now.
    NoDestination,
    /// The space, its readers or the copy changed after the review.
    DestinationChanged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileLearningNoteState {
    /// Waits for the owner and has no effect.
    Proposed,
    Active,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileLearningNoteAssertion {
    Stated,
    Observed,
    /// Unconfirmed and always shown as such.
    Guess,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileLearningNoteSource {
    OwnerEntry,
    OwnerMessage,
    VerifiedWork,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileLearningConfidence {
    Low,
    Medium,
    High,
}

/// One short note. The commands name it by its position on its page. No
/// `Debug`, because the text is private.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileLearningNote {
    /// Name of a built-in field or of one that the owner defined.
    pub field: String,
    pub text: String,
    pub reason: String,
    pub sources: Vec<MobileLearningNoteSource>,
    pub assertion: MobileLearningNoteAssertion,
    pub scope: MobileLearningScope,
    pub project: Option<String>,
    /// None means unknown.
    pub confidence: Option<MobileLearningConfidence>,
    /// None means unknown.
    pub observed_at: Option<String>,
    /// None means no known end.
    pub valid_until: Option<String>,
    pub expired: bool,
    pub sensitivity: MobileSensitivity,
    /// The note may reach the model once its field is also disclosed.
    pub for_model: bool,
    pub state: MobileLearningNoteState,
    /// `Share` can follow. The host decides again.
    pub shareable: bool,
}

/// A shared space that this assistant may write lessons to.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileLearningDestination {
    pub space: String,
    /// None lasts until the owner takes the right back.
    pub until: Option<String>,
    /// The first assistants that can read the space.
    pub readers: Vec<String>,
    /// All of them, also those that `readers` does not name.
    pub reader_count: u32,
}

/// One assistant with a read right, whatever that right is worth now.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileLearningReader {
    pub instance: String,
    pub state: MobileSharedMemoryState,
    /// None means unknown.
    pub provider: Option<String>,
    pub model: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileLearningCopyState {
    Current,
    /// The note behind the copy may no longer be shared as it is.
    SourceChanged,
}

/// A lesson that this assistant shared before.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileLearningCopy {
    pub space: String,
    pub updated: String,
    /// None means that the text cannot be read now.
    pub text: Option<String>,
    pub state: MobileLearningCopyState,
    /// `Unshare` can follow. The host decides again.
    pub removable: bool,
}

/// Exactly the change that `Confirm` sends, in the words of the review.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileLearningChange {
    Limit {
        field: MobileLearnedField,
        scope: MobileLearningScope,
        remaining_before: u16,
        remaining: u16,
        interval_before: u32,
        interval_seconds: u32,
        expires_before: String,
        expires_at: String,
    },
    /// Removes the permission and keeps the learned value.
    Manual {
        field: MobileLearnedField,
        scope: MobileLearningScope,
        value: Option<MobilePersonaLearnedValue>,
    },
    Pause,
    Resume,
    Pin {
        field: MobileLearnedField,
    },
    Unpin {
        field: MobileLearnedField,
    },
    Correct {
        field: MobileLearnedField,
        scope: MobileLearningScope,
        before: MobilePersonaLearnedValue,
        after: MobilePersonaLearnedValue,
    },
    /// Removes the learned value and the permission.
    Forget {
        field: MobileLearnedField,
        scope: MobileLearningScope,
        value: MobilePersonaLearnedValue,
    },
    /// Whether this conversation may be learned from and summarised.
    Remember {
        remember: bool,
    },
}

/// Every step refers to the page of the passed review. An index is the
/// position in the rows of that page.
#[derive(Clone, uniffi::Enum)]
pub enum MobileLearningCommand {
    /// The current state with the switch of this conversation. None is the main
    /// one.
    Load {
        #[uniffi(default = None)]
        thread: Option<String>,
    },
    /// The newest checks.
    Activity,
    /// The checks after those of this activity page.
    More,
    /// Previews a narrower permission. None keeps the current limit.
    Limit {
        index: u32,
        remaining: Option<u16>,
        interval_seconds: Option<u32>,
        /// Counted from the time at which the host read the page.
        ends_in_seconds: Option<u32>,
    },
    Manual {
        index: u32,
    },
    Pause,
    Resume,
    Pin {
        field: MobileLearnedField,
    },
    Unpin {
        field: MobileLearnedField,
    },
    Correct {
        index: u32,
        value: MobilePersonaLearnedValue,
    },
    Forget {
        index: u32,
    },
    Remember {
        remember: bool,
    },
    /// Sends exactly the previewed change once.
    Confirm,
    /// Sends the same request again. The host never applies it twice.
    Retry,
    /// The first notes.
    Notes,
    /// The notes after those of this notes page.
    MoreNotes,
    /// Shared copies and possible destinations. Asked with a notes page, the
    /// answer still refers to the notes of that page.
    Sharing,
    /// The copies after those of this sharing page.
    MoreCopies,
    /// Previews a share. Both positions are the ones of the passed page.
    Share {
        note: u32,
        destination: u32,
        /// None keeps the stored wording.
        text: Option<String>,
    },
    /// Previews taking back one copy.
    Unshare {
        index: u32,
    },
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileLearningResult {
    View {
        persona_revision: u64,
        /// Time of the host at which it read the state.
        checked_at: String,
        /// False if this device may only read.
        writable: bool,
        paused: bool,
        /// Messages that wait for a decision.
        pending: u16,
        /// Whether this conversation is learned from. None means unknown and
        /// is never shown as remembered.
        remembered: Option<bool>,
        fields: Vec<MobileLearningFieldRow>,
        rows: Vec<MobileLearningRow>,
    },
    Activity {
        rows: Vec<MobileLearningActivityRow>,
        more: bool,
    },
    Review {
        change: MobileLearningChange,
        /// The change only takes something away from learning.
        narrows: bool,
        /// Waiting messages that the change removes.
        discards: u16,
        values_removed: u16,
    },
    Applied {
        receipt: String,
        /// The same request had already been applied.
        replayed: bool,
    },
    /// This already applies.
    Unchanged,
    Refused {
        reason: MobileLearningRefusal,
    },
    /// The state changed in the meantime.
    Changed,
    /// This device may only read.
    Protected,
    Notes {
        rows: Vec<MobileLearningNote>,
        more: bool,
    },
    Sharing {
        /// Only on the first page.
        destinations: Vec<MobileLearningDestination>,
        copies: Vec<MobileLearningCopy>,
        more: bool,
    },
    /// Everything that `Confirm` sends or takes back.
    ShareReview {
        /// False if a copy is taken back.
        shares: bool,
        space: String,
        /// The exact text. None means that the copy cannot be read now.
        text: Option<String>,
        readers: Vec<MobileLearningReader>,
        /// End of the right to write. None lasts until the owner ends it.
        until: Option<String>,
        sources: Vec<MobileLearningNoteSource>,
        /// An earlier copy of the same lesson is corrected.
        replaces: bool,
        /// The space already holds this text.
        duplicate: bool,
    },
    Shared {
        receipt: String,
        /// The same request had already been applied.
        replayed: bool,
        /// False if a copy was taken back.
        shares: bool,
    },
}

/// Permission for the next step on one page. A preview and an open change are
/// single-use. Every other page can be used again until it expires.
#[derive(uniffi::Object)]
pub struct MobileLearningReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

#[derive(uniffi::Record)]
pub struct MobileLearningPage {
    pub status: Status,
    /// Zero for an open change that was possibly sent. Its retry never expires.
    pub valid_for_millis: u64,
    pub result: Option<MobileLearningResult>,
    /// Absent if only a new read can follow.
    pub review: Option<Arc<MobileLearningReview>>,
}

impl MobileLearningPage {
    fn missing(status: Status) -> Self {
        Self {
            status,
            valid_for_millis: 0,
            result: None,
            review: None,
        }
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// One step of the learning control. Only `Load` starts without a review.
    /// Reads and previews can use the review of their page again, while
    /// `Confirm` and `Retry` consume it. After `Unconfirmed` the change may
    /// have taken effect: only `Retry` with the returned review may follow. It
    /// sends the identical request, which the host never applies twice.
    pub async fn learning_control(
        &self,
        command: MobileLearningCommand,
        review: Option<Arc<MobileLearningReview>>,
    ) -> MobileLearningPage {
        #[cfg(feature = "onion")]
        {
            self.control_learning(command, review).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (command, review);
            MobileLearningPage::missing(Status::Unsupported)
        }
    }
}

#[cfg(feature = "onion")]
#[derive(Clone)]
struct Authority {
    grant: NonZeroU64,
    until: Instant,
    state: Bound,
}

/// What the next command can refer to.
#[cfg(feature = "onion")]
#[derive(Clone)]
enum Bound {
    View(View),
    Activity {
        expected: u64,
        next: Option<u16>,
    },
    Notes(Notes),
    Sharing(Sharing),
    Reviewed(Attempt),
    /// A confirmed change without an answer.
    Open {
        attempt: Attempt,
        /// It possibly reached the host, so a retry only asks for its outcome.
        sent: bool,
    },
}

#[cfg(feature = "onion")]
#[derive(Clone)]
struct View {
    /// The conversation whose switch is shown. None is the main one.
    thread: Option<AssistantThreadId>,
    expected: u64,
    checked_at: Timestamp,
    writable: bool,
    /// One entry per displayed row in the same order.
    rows: Vec<Row>,
}

/// The host side of one page of notes.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Notes {
    expected: u64,
    next: Option<u16>,
    /// One entry per displayed note, with whether it can be shared.
    rows: Vec<(ContentDigest, bool)>,
}

/// One page of copies with the notes page and the destinations before it.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Sharing {
    expected: u64,
    writable: bool,
    next: Option<u16>,
    copies: Vec<Copied>,
    kept: Kept,
}

/// Space, entry and revision of one copy.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Copied {
    space: String,
    fact: String,
    revision: u64,
}

/// What a sharing page takes over from the page before it.
#[cfg(feature = "onion")]
#[derive(Clone, Default)]
struct Kept {
    notes: Option<Notes>,
    destinations: Vec<String>,
}

/// The host side of one displayed row.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Row {
    slot: AssistantLearningSlot,
    /// None for a value whose slot the host did not report.
    state: Option<AssistantLearningSlotRow>,
    preference: Option<AssistantLearnedPreference>,
    limitable: bool,
    correctable: bool,
}

/// One change with everything its request needs. The host compares all of it,
/// so a retry must not differ in anything.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Attempt {
    expected: u64,
    change: AssistantLearningControlChange,
    review: String,
    review_until: Timestamp,
    request_id: String,
}

#[cfg(feature = "onion")]
impl Attempt {
    fn action(&self) -> AssistantLearningControlAction {
        AssistantLearningControlAction::Apply {
            expected: self.expected,
            change: self.change.clone(),
            review: self.review.clone(),
            review_until: self.review_until,
            request_id: self.request_id.clone(),
        }
    }
}

/// A change in the words of the host and of the review.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Proposal {
    expected: u64,
    change: AssistantLearningControlChange,
    shown: MobileLearningChange,
}

/// What the answer to a step refers to besides itself.
#[cfg(feature = "onion")]
enum Before {
    Nothing,
    /// The conversation whose switch a status shows. None is the main one.
    Conversation(Option<AssistantThreadId>),
    Proposal(Proposal),
    /// A change whose review the host words itself, or one that is sent.
    Change {
        expected: u64,
        change: AssistantLearningControlChange,
    },
    Page(Kept),
}

/// The exchange behind a command.
#[cfg(feature = "onion")]
enum Step {
    Read(AssistantLearningControlAction),
    /// The next page still needs a part of this one.
    Follow {
        offset: u16,
        kept: Kept,
    },
    Preview(Proposal),
    /// Expected generation and change of a share or its withdrawal.
    PreviewShare {
        expected: u64,
        change: AssistantLearningControlChange,
    },
    Write {
        attempt: Attempt,
        sent: bool,
    },
}

#[cfg(feature = "onion")]
impl Bound {
    /// Only the page that offered a step can give it.
    fn step(self, command: MobileLearningCommand) -> Result<Step, Status> {
        use AssistantLearningControlAction as Action;
        use MobileLearningCommand as Command;
        match (self, command) {
            (Self::View(_), Command::Activity) => Ok(Step::Read(Action::Activity {
                offset: 0,
                expected: None,
            })),
            (
                Self::Activity {
                    expected,
                    next: Some(offset),
                },
                Command::More,
            ) => Ok(Step::Read(Action::Activity {
                offset,
                expected: Some(expected),
            })),
            (Self::View(_), Command::Notes) => Ok(Step::Read(Action::Notes {
                offset: 0,
                expected: None,
            })),
            (Self::View(_), Command::Sharing) => Ok(Step::Follow {
                offset: 0,
                kept: Kept::default(),
            }),
            (
                Self::Notes(Notes {
                    expected,
                    next: Some(offset),
                    ..
                }),
                Command::MoreNotes,
            ) => Ok(Step::Read(Action::Notes {
                offset,
                expected: Some(expected),
            })),
            (Self::Notes(notes), Command::Sharing) => Ok(Step::Follow {
                offset: 0,
                kept: Kept {
                    notes: Some(notes),
                    destinations: Vec::new(),
                },
            }),
            (
                Self::Sharing(Sharing {
                    next: Some(offset),
                    kept,
                    ..
                }),
                Command::MoreCopies,
            ) => Ok(Step::Follow { offset, kept }),
            (Self::Sharing(page), command) => page.propose(command),
            (Self::View(view), command) => view.propose(command).map(Step::Preview),
            (Self::Reviewed(attempt), Command::Confirm) => Ok(Step::Write {
                attempt,
                sent: false,
            }),
            (Self::Open { attempt, sent }, Command::Retry) => Ok(Step::Write { attempt, sent }),
            _ => Err(Status::RefreshRequired),
        }
    }
}

#[cfg(feature = "onion")]
impl Sharing {
    /// A share or its withdrawal. A note comes only from the kept notes page
    /// and a destination only from the list of the host.
    fn propose(self, command: MobileLearningCommand) -> Result<Step, Status> {
        use AssistantLearningControlChange as Change;
        use MobileLearningCommand as Command;
        fn at<T>(mut rows: Vec<T>, index: u32) -> Result<T, Status> {
            let index = usize::try_from(index).map_err(|_| Status::RefreshRequired)?;
            if index >= rows.len() {
                return Err(Status::RefreshRequired);
            }
            Ok(rows.swap_remove(index))
        }
        let (expected, change) = match command {
            Command::Share {
                note,
                destination,
                text,
            } => {
                let notes = self.kept.notes.ok_or(Status::RefreshRequired)?;
                let (note, shareable) = at(notes.rows, note)?;
                if !shareable {
                    return Err(Status::RefreshRequired);
                }
                let space = at(self.kept.destinations, destination)?;
                (notes.expected, Change::Share { note, space, text })
            }
            Command::Unshare { index } => {
                let Copied {
                    space,
                    fact,
                    revision,
                } = at(self.copies, index)?;
                (
                    self.expected,
                    Change::Unshare {
                        space,
                        fact,
                        revision,
                    },
                )
            }
            _ => return Err(Status::RefreshRequired),
        };
        if !self.writable {
            return Err(Status::Denied);
        }
        Ok(Step::PreviewShare { expected, change })
    }
}

#[cfg(feature = "onion")]
impl View {
    /// One change of this page. It is previewed by the host before it can be
    /// confirmed.
    fn propose(&self, command: MobileLearningCommand) -> Result<Proposal, Status> {
        use AssistantLearningControlChange as Change;
        use MobileLearningChange as Shown;
        use MobileLearningCommand as Command;
        if !self.writable {
            return Err(Status::Denied);
        }
        let (change, shown) = match command {
            Command::Pause => (Change::Pause {}, Shown::Pause),
            Command::Resume => (Change::Resume {}, Shown::Resume),
            Command::Pin { field } => (
                Change::Pin {
                    field: field.into(),
                },
                Shown::Pin { field },
            ),
            Command::Unpin { field } => (
                Change::Unpin {
                    field: field.into(),
                },
                Shown::Unpin { field },
            ),
            Command::Remember { remember } => {
                // The conversation of a project follows the rules of the project.
                if self
                    .thread
                    .as_ref()
                    .is_some_and(|thread| thread.project_part().is_some())
                {
                    return Err(Status::Denied);
                }
                (
                    Change::Conversation {
                        thread: self.thread.clone(),
                        remember,
                    },
                    Shown::Remember { remember },
                )
            }
            Command::Limit {
                index,
                remaining,
                interval_seconds,
                ends_in_seconds,
            } => {
                let row = self.row(index)?;
                let policy = row
                    .policy()
                    .filter(|_| row.limitable)
                    .ok_or(Status::RefreshRequired)?;
                let limits = narrowed(
                    policy,
                    self.checked_at,
                    (remaining, interval_seconds, ends_in_seconds),
                )
                .ok_or(Status::Denied)?;
                limit(row.slot, policy, limits)
            }
            Command::Manual { index } => {
                let row = self.row(index)?;
                row.policy().ok_or(Status::RefreshRequired)?;
                (
                    Change::SetManual { slot: row.slot },
                    Shown::Manual {
                        field: row.slot.field.into(),
                        scope: row.slot.scope.into(),
                        value: row.preference.as_ref().map(|learned| learned.value.into()),
                    },
                )
            }
            Command::Correct { index, value } => {
                let row = self.row(index)?;
                let learned = row
                    .preference
                    .as_ref()
                    .filter(|_| row.correctable)
                    .ok_or(Status::RefreshRequired)?;
                (
                    Change::Correct {
                        slot: row.slot,
                        value: learned_value(value).ok_or(Status::Denied)?,
                        replaces: learned.reference,
                    },
                    Shown::Correct {
                        field: row.slot.field.into(),
                        scope: row.slot.scope.into(),
                        before: learned.value.into(),
                        after: value,
                    },
                )
            }
            Command::Forget { index } => {
                let row = self.row(index)?;
                let learned = row.preference.as_ref().ok_or(Status::RefreshRequired)?;
                (
                    Change::Forget { slot: row.slot },
                    Shown::Forget {
                        field: row.slot.field.into(),
                        scope: row.slot.scope.into(),
                        value: learned.value.into(),
                    },
                )
            }
            Command::Load { .. }
            | Command::Activity
            | Command::More
            | Command::Confirm
            | Command::Retry
            | Command::Notes
            | Command::MoreNotes
            | Command::Sharing
            | Command::MoreCopies
            | Command::Share { .. }
            | Command::Unshare { .. } => return Err(Status::RefreshRequired),
        };
        Ok(Proposal {
            expected: self.expected,
            change,
            shown,
        })
    }

    fn row(&self, index: u32) -> Result<&Row, Status> {
        usize::try_from(index)
            .ok()
            .and_then(|index| self.rows.get(index))
            .ok_or(Status::RefreshRequired)
    }
}

#[cfg(feature = "onion")]
impl Row {
    fn policy(&self) -> Option<&AssistantLearningPolicy> {
        self.state.as_ref()?.policy.as_ref()
    }
}

/// Checks, interval and end of a permission.
#[cfg(feature = "onion")]
type Limits = (u16, u32, Timestamp);

/// The wanted limits, of which every named one must be narrower than before.
/// A device can never go beyond the stored permission.
#[cfg(feature = "onion")]
fn narrowed(
    policy: &AssistantLearningPolicy,
    checked_at: Timestamp,
    wanted: (Option<u16>, Option<u32>, Option<u32>),
) -> Option<Limits> {
    let (remaining, interval_seconds, ends_in_seconds) = wanted;
    if remaining.is_none() && interval_seconds.is_none() && ends_in_seconds.is_none() {
        return None;
    }
    let remaining = match remaining {
        None => policy.remaining,
        Some(checks) => (1..policy.remaining).contains(&checks).then_some(checks)?,
    };
    let interval_seconds = match interval_seconds {
        None => policy.interval_seconds,
        Some(seconds) => (seconds > policy.interval_seconds).then_some(seconds)?,
    };
    let expires_at = match ends_in_seconds {
        None => policy.expires_at,
        Some(seconds) => checked_at
            .checked_add(SignedDuration::from_secs(seconds.into()))
            .ok()
            .filter(|end| *end > checked_at && *end < policy.expires_at)?,
    };
    Some((remaining, interval_seconds, expires_at))
}

#[cfg(feature = "onion")]
fn limit(
    slot: AssistantLearningSlot,
    policy: &AssistantLearningPolicy,
    (remaining, interval_seconds, expires_at): Limits,
) -> (AssistantLearningControlChange, MobileLearningChange) {
    (
        AssistantLearningControlChange::Configure {
            slot,
            mode: AssistantLearningMode::Propose,
            sources: vec![AssistantLearningSource::OwnerMessages],
            interval_seconds,
            budget: remaining,
            expires_at,
            allow_model: false,
            allow_remote_review: true,
        },
        MobileLearningChange::Limit {
            field: slot.field.into(),
            scope: slot.scope.into(),
            remaining_before: policy.remaining,
            remaining,
            interval_before: policy.interval_seconds,
            interval_seconds,
            expires_before: policy.expires_at.to_string(),
            expires_at: expires_at.to_string(),
        },
    )
}

/// The permission read just before the first page already ended the view of a
/// withdrawn grant, so a refused read never does.
#[cfg(feature = "onion")]
fn refused_read(status: Status, first: bool) -> Status {
    match status {
        // Refused before the request, so the host does not have the function.
        Status::Denied if first => Status::Unsupported,
        Status::Revoked if first => Status::Unavailable,
        Status::Revoked => Status::RefreshRequired,
        status => status,
    }
}

/// The host can still refuse after it stored a part of the change. An attempt
/// that was possibly sent before stays open, whatever its retry reports.
#[cfg(feature = "onion")]
fn lost(status: Status, sent: bool) -> Status {
    match status {
        _ if sent => Status::Unconfirmed,
        Status::Revoked | Status::Denied | Status::Busy => Status::Unconfirmed,
        status => status,
    }
}

/// `Protected` says nothing about an attempt that was possibly sent before.
#[cfg(feature = "onion")]
fn settles(result: &AssistantLearningControlResult, sent: bool) -> bool {
    !(sent && matches!(result, AssistantLearningControlResult::Protected {}))
}

/// How long an unsent change stays valid, counted from the start of the call
/// like every other page. Zero once its review has expired.
#[cfg(feature = "onion")]
fn unsent_millis(until: Instant, started: Instant, now: Instant) -> u64 {
    if now >= until {
        return 0;
    }
    u64::try_from(until.saturating_duration_since(started).as_millis()).unwrap_or_default()
}

/// Facts about one answer that its rows refer to.
#[cfg(feature = "onion")]
#[derive(Clone, Copy)]
struct Source {
    generation: u64,
    persona_revision: u64,
    checked_at: Timestamp,
    writable: bool,
}

/// The parts of the status that decide about every row.
#[cfg(feature = "onion")]
#[derive(Clone, Copy)]
struct Situation {
    writable: bool,
    paused: bool,
    /// Only the main conversation decides about a correction. Its choice is not
    /// part of the status of a named one, so there the host alone decides.
    included: bool,
    checked_at: Timestamp,
}

/// Whether this device can narrow the permission of the slot. This only hides
/// choices, and an unknown fact hides them too.
#[cfg(feature = "onion")]
fn limitable(
    situation: Situation,
    field: Option<&AssistantLearningFieldRow>,
    row: &AssistantLearningSlotRow,
) -> bool {
    situation.writable
        && !situation.paused
        && row.mode == AssistantLearningMode::Propose
        && matches!(
            row.slot.field,
            AssistantLearnedField::CommunicationStyle | AssistantLearnedField::Interests
        )
        && row.policy.as_ref().is_some_and(|policy| {
            policy.allow_remote_review
                && !policy.allow_model
                && policy.remaining > 0
                && policy.expires_at > situation.checked_at
        })
        && field.is_some_and(|field| {
            !field.pinned && !field.owner_set && field.ceiling != AssistantLearningMode::Manual
        })
}

/// One row per slot, then every value whose slot the host did not report.
#[cfg(feature = "onion")]
fn rows(
    situation: Situation,
    fields: &[AssistantLearningFieldRow],
    slots: Vec<AssistantLearningSlotRow>,
    mut preferences: Vec<AssistantLearnedPreference>,
) -> Vec<Row> {
    let mut rows: Vec<_> = slots
        .into_iter()
        .map(|state| {
            let preference = preferences
                .iter()
                .position(|learned| learned.slot == state.slot)
                .map(|index| preferences.remove(index));
            let field = fields.iter().find(|row| row.field == state.slot.field);
            let limitable = limitable(situation, field, &state);
            Row {
                slot: state.slot,
                correctable: limitable && preference.is_some() && situation.included,
                limitable,
                state: Some(state),
                preference,
            }
        })
        .collect();
    rows.extend(preferences.into_iter().map(|learned| Row {
        slot: learned.slot,
        state: None,
        preference: Some(learned),
        limitable: false,
        correctable: false,
    }));
    rows
}

#[cfg(feature = "onion")]
fn displayed(row: &Row, checked_at: Timestamp) -> MobileLearningRow {
    let state = row.state.as_ref();
    MobileLearningRow {
        field: row.slot.field.into(),
        scope: row.slot.scope.into(),
        mode: state.map(|state| state.mode.into()),
        policy: row.policy().map(|policy| MobileLearningPolicy {
            sources: policy.sources.iter().copied().map(Into::into).collect(),
            interval_seconds: policy.interval_seconds,
            remaining: policy.remaining,
            expires_at: policy.expires_at.to_string(),
            expired: policy.expires_at <= checked_at,
            allow_model: policy.allow_model,
            allow_remote_review: policy.allow_remote_review,
        }),
        last_check: state
            .and_then(|state| state.last_check)
            .map(|time| time.to_string()),
        incomplete: state.is_some_and(|state| state.incomplete),
        learned: row
            .preference
            .as_ref()
            .map(|learned| MobileLearnedPreference {
                value: learned.value.into(),
                explicit: learned.explicit,
                evidence: learned.evidence.as_ref().map(Into::into),
                sensitivity: learned.sensitivity.into(),
                valid_until: learned.valid_until.map(|time| time.to_string()),
            }),
        limitable: row.limitable,
        correctable: row.correctable,
    }
}

/// What the page shows and what may follow it. The reply was already checked
/// against its request.
#[cfg(feature = "onion")]
fn project(
    result: AssistantLearningControlResult,
    source: Source,
    before: Before,
) -> Result<(MobileLearningResult, Option<Bound>), Status> {
    use AssistantLearningControlResult as Host;
    use MobileLearningResult as Shown;
    Ok(match result {
        Host::Status {
            paused,
            fields,
            slots,
            preferences,
            pending,
            conversation,
        } => {
            let Before::Conversation(thread) = before else {
                return Err(Status::Unavailable);
            };
            let remembered = conversation.map(|memory| memory.remember);
            let situation = Situation {
                writable: source.writable,
                paused,
                included: thread.is_some() || remembered == Some(true),
                checked_at: source.checked_at,
            };
            let rows = rows(situation, &fields, slots, preferences);
            let shown = Shown::View {
                persona_revision: source.persona_revision,
                checked_at: source.checked_at.to_string(),
                writable: source.writable,
                paused,
                pending,
                remembered,
                fields: fields.into_iter().map(Into::into).collect(),
                rows: rows
                    .iter()
                    .map(|row| displayed(row, source.checked_at))
                    .collect(),
            };
            let next = Bound::View(View {
                thread,
                expected: source.generation,
                checked_at: source.checked_at,
                writable: source.writable,
                rows,
            });
            (shown, Some(next))
        }
        Host::Activity { rows, next_offset } => (
            Shown::Activity {
                rows: rows.into_iter().map(Into::into).collect(),
                more: next_offset.is_some(),
            },
            Some(Bound::Activity {
                expected: source.generation,
                next: next_offset,
            }),
        ),
        Host::Review {
            review,
            review_until,
            discards,
            preferences_removed,
        } => {
            let Before::Proposal(Proposal {
                expected,
                change,
                shown,
            }) = before
            else {
                return Err(Status::Unavailable);
            };
            let shown = Shown::Review {
                change: shown,
                narrows: change.narrows(),
                discards,
                values_removed: preferences_removed,
            };
            let next = reviewed(expected, change, review, review_until);
            (shown, Some(next))
        }
        Host::Applied {
            receipt, replayed, ..
        } => (
            Shown::Applied {
                receipt: receipt.to_string(),
                replayed,
            },
            None,
        ),
        Host::Unchanged {} => (Shown::Unchanged, None),
        Host::Refused { reason } => (
            Shown::Refused {
                reason: reason.into(),
            },
            None,
        ),
        Host::NoteFields { .. } | Host::NoteReview { .. } | Host::NoteRefused { .. } => {
            return Err(Status::Unavailable);
        }
        Host::Conflict {} => (Shown::Changed, None),
        Host::Protected {} => (Shown::Protected, None),
        Host::Notes { rows, next_offset } => {
            let next = Bound::Notes(Notes {
                expected: source.generation,
                next: next_offset,
                rows: rows
                    .iter()
                    .map(|note| (note.id, note.shareable && source.writable))
                    .collect(),
            });
            let shown = Shown::Notes {
                rows: rows
                    .into_iter()
                    .map(|note| displayed_note(note, source.writable))
                    .collect(),
                more: next_offset.is_some(),
            };
            (shown, Some(next))
        }
        Host::Sharing {
            destinations,
            copies,
            next_offset,
        } => {
            let Before::Page(mut kept) = before else {
                return Err(Status::Unavailable);
            };
            // Only the first page names them, and later ones refer to it.
            if !destinations.is_empty() {
                kept.destinations = destinations.iter().map(|row| row.space.clone()).collect();
            }
            let next = Bound::Sharing(Sharing {
                expected: source.generation,
                writable: source.writable,
                next: next_offset,
                copies: copies
                    .iter()
                    .map(|copy| Copied {
                        space: copy.space.clone(),
                        fact: copy.fact.clone(),
                        revision: copy.revision,
                    })
                    .collect(),
                kept,
            });
            let shown = Shown::Sharing {
                destinations: destinations.into_iter().map(Into::into).collect(),
                copies: copies
                    .into_iter()
                    .map(|copy| displayed_copy(copy, source.writable))
                    .collect(),
                more: next_offset.is_some(),
            };
            (shown, Some(next))
        }
        Host::ShareReview {
            review,
            review_until,
            space,
            text,
            readers,
            until,
            sources,
            replaces,
            duplicate,
        } => {
            let Before::Change { expected, change } = before else {
                return Err(Status::Unavailable);
            };
            let shown = Shown::ShareReview {
                shares: shares(&change),
                space,
                text,
                readers: readers.into_iter().map(Into::into).collect(),
                until: until.map(|time| time.to_string()),
                sources: sources.into_iter().map(Into::into).collect(),
                replaces,
                duplicate,
            };
            let next = reviewed(expected, change, review, review_until);
            (shown, Some(next))
        }
        Host::Shared {
            receipt, replayed, ..
        } => {
            let Before::Change { change, .. } = before else {
                return Err(Status::Unavailable);
            };
            let shown = Shown::Shared {
                receipt: receipt.to_string(),
                replayed,
                shares: shares(&change),
            };
            (shown, None)
        }
    })
}

#[cfg(feature = "onion")]
fn reviewed(
    expected: u64,
    change: AssistantLearningControlChange,
    review: String,
    review_until: Timestamp,
) -> Bound {
    Bound::Reviewed(Attempt {
        expected,
        change,
        review,
        review_until,
        // Made once for this preview and never again.
        request_id: SessionId::new().as_str().to_owned(),
    })
}

/// Whether text leaves the assistant. Otherwise a copy is taken back.
#[cfg(feature = "onion")]
fn shares(change: &AssistantLearningControlChange) -> bool {
    matches!(change, AssistantLearningControlChange::Share { .. })
}

#[cfg(feature = "onion")]
fn displayed_note(note: AssistantLearningNote, writable: bool) -> MobileLearningNote {
    MobileLearningNote {
        field: note.field,
        text: note.text,
        reason: note.reason,
        sources: note.sources.into_iter().map(Into::into).collect(),
        assertion: note.assertion.into(),
        scope: note.scope.into(),
        project: note.project,
        confidence: note.confidence.map(Into::into),
        observed_at: note.observed_at.map(|time| time.to_string()),
        valid_until: note.valid_until.map(|time| time.to_string()),
        expired: note.expired,
        sensitivity: note.sensitivity.into(),
        for_model: note.for_model,
        state: note.state.into(),
        shareable: note.shareable && writable,
    }
}

#[cfg(feature = "onion")]
fn displayed_copy(copy: AssistantLearningSharedCopy, writable: bool) -> MobileLearningCopy {
    MobileLearningCopy {
        space: copy.space,
        updated: copy.updated.to_string(),
        text: copy.text,
        state: copy.state.into(),
        removable: writable,
    }
}

#[cfg(feature = "onion")]
impl MobileLearningReview {
    /// A change is taken out before any suspension. Another page stays, so
    /// going back to it needs no new read.
    fn open(&self) -> Option<Authority> {
        let mut slot = self.page.lock().ok()?;
        let single = matches!(
            slot.as_ref()?.state,
            Bound::Reviewed(_) | Bound::Open { .. }
        );
        if single { slot.take() } else { slot.clone() }
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    async fn control_learning(
        &self,
        command: MobileLearningCommand,
        reviewed: Option<Arc<MobileLearningReview>>,
    ) -> MobileLearningPage {
        let started = Instant::now();
        let Some(review) = reviewed else {
            return match command {
                MobileLearningCommand::Load { thread } => self
                    .load_learning_control(started, thread)
                    .await
                    .unwrap_or_else(MobileLearningPage::missing),
                _ => MobileLearningPage::missing(Status::RefreshRequired),
            };
        };
        if !review.reader.ptr_eq(&Arc::downgrade(&self.reader)) {
            return MobileLearningPage::missing(Status::RefreshRequired);
        }
        let Some(saved) = review.open() else {
            return MobileLearningPage::missing(Status::RefreshRequired);
        };
        // Only a lookup may follow, also after the review has expired.
        let sent = matches!(saved.state, Bound::Open { sent: true, .. });
        let unsettled = sent.then(|| saved.clone());
        let Authority {
            grant,
            until,
            state,
        } = saved;
        let live = self.reader.current() && (sent || started < until);
        let step = if live {
            state.step(command)
        } else {
            Err(Status::RefreshRequired)
        };
        let (action, before) = match (step, unsettled) {
            (Err(_), Some(open)) => {
                return self.learning_control_open(started, Status::Unconfirmed, open);
            }
            (Err(status), None) => return MobileLearningPage::missing(status),
            (Ok(Step::Write { attempt, sent }), _) => {
                return self
                    .apply_learning_control(started, grant, until, attempt, sent)
                    .await;
            }
            (Ok(Step::Read(action)), _) => (action, Before::Nothing),
            (Ok(Step::Follow { offset, kept }), _) => (
                AssistantLearningControlAction::Sharing { offset },
                Before::Page(kept),
            ),
            (Ok(Step::Preview(proposal)), _) => (
                AssistantLearningControlAction::Preview {
                    expected: proposal.expected,
                    change: proposal.change.clone(),
                },
                Before::Proposal(proposal),
            ),
            (Ok(Step::PreviewShare { expected, change }), _) => (
                AssistantLearningControlAction::Preview {
                    expected,
                    change: change.clone(),
                },
                Before::Change { expected, change },
            ),
        };
        self.read_learning_control(started, grant, until, action, before)
            .await
            .unwrap_or_else(MobileLearningPage::missing)
    }

    fn learning_control_request(
        &self,
        grant_revision: NonZeroU64,
        action: AssistantLearningControlAction,
    ) -> AssistantLearningControlRequest {
        AssistantLearningControlRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            action,
        }
    }

    async fn load_learning_control(
        &self,
        started: Instant,
        thread: Option<String>,
    ) -> Result<MobileLearningPage, Status> {
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let thread = thread
            .as_deref()
            .map(AssistantThreadId::parse)
            .transpose()
            .map_err(|_| Status::Denied)?;
        let permissions = self
            .exchange_permissions(
                AssistantPermissionsRequest {
                    instance: self.reader.expected.clone(),
                    definition: self.definition.clone(),
                    config_revision: self.config_revision,
                },
                false,
            )
            .await?;
        let required = [
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ];
        if !required
            .iter()
            .all(|right| permissions.capabilities.contains(right))
        {
            return Err(Status::Denied);
        }
        let budget =
            valid_interval(permissions.checked_at, permissions.expires_at).min(LEASE_MILLIS);
        self.read_learning_control(
            started,
            permissions.grant_revision,
            started + Duration::from_millis(budget),
            AssistantLearningControlAction::Status {
                thread: thread.clone(),
            },
            Before::Conversation(thread),
        )
        .await
    }

    /// One read or preview. It stores nothing and is never repeated here.
    async fn read_learning_control(
        &self,
        started: Instant,
        grant: NonZeroU64,
        until: Instant,
        action: AssistantLearningControlAction,
        before: Before,
    ) -> Result<MobileLearningPage, Status> {
        let first = matches!(action, AssistantLearningControlAction::Status { .. });
        let request = self.learning_control_request(grant, action);
        if request.validate().is_err() {
            return Err(Status::Denied);
        }
        let reply = self
            .exchange_learning_control(request, (false, Some(until)))
            .await
            .map_err(|status| refused_read(status, first))?;
        let page = self.learning_control_page(started, reply, before)?;
        if page.valid_for_millis == 0 {
            return Err(Status::RefreshRequired);
        }
        Ok(page)
    }

    /// Sends one confirmed change once, or asks again for its outcome.
    async fn apply_learning_control(
        &self,
        started: Instant,
        grant: NonZeroU64,
        until: Instant,
        attempt: Attempt,
        sent: bool,
    ) -> MobileLearningPage {
        let open = |status, sent| {
            self.learning_control_open(
                started,
                status,
                Authority {
                    grant,
                    until,
                    state: Bound::Open {
                        attempt: attempt.clone(),
                        sent,
                    },
                },
            )
        };
        let request = self.learning_control_request(grant, attempt.action());
        if request.validate().is_err() {
            return if sent {
                open(Status::Unconfirmed, true)
            } else {
                MobileLearningPage::missing(Status::Denied)
            };
        }
        let before = Before::Change {
            expected: attempt.expected,
            change: attempt.change.clone(),
        };
        let operation = (true, (!sent).then_some(until));
        match self.exchange_learning_control(request, operation).await {
            Ok(reply) if settles(&reply.result, sent) => self
                .learning_control_page(started, reply, before)
                .unwrap_or_else(|_| open(Status::Unconfirmed, true)),
            Ok(_) => open(Status::Unconfirmed, true),
            Err(status) => match lost(status, sent) {
                Status::Unconfirmed => open(Status::Unconfirmed, true),
                // The connection failed, so nothing was sent.
                Status::Unavailable => open(Status::Unavailable, false),
                status => MobileLearningPage::missing(status),
            },
        }
    }

    /// A page whose time is already over is valid for zero milliseconds and
    /// has no review.
    fn learning_control_page(
        &self,
        started: Instant,
        reply: AssistantLearningControlReply,
        before: Before,
    ) -> Result<MobileLearningPage, Status> {
        let AssistantLearningControlReply {
            grant_revision,
            generation,
            persona_revision,
            checked_at,
            expires_at,
            writable,
            result,
            ..
        } = reply;
        let expires = match &result {
            AssistantLearningControlResult::Review { review_until, .. }
            | AssistantLearningControlResult::ShareReview { review_until, .. } => {
                expires_at.min(*review_until)
            }
            _ => expires_at,
        };
        let source = Source {
            generation,
            persona_revision,
            checked_at,
            writable,
        };
        let (result, next) = project(result, source, before)?;
        let valid = valid_interval(checked_at, expires).min(LEASE_MILLIS);
        let until = started + Duration::from_millis(valid);
        let live = Instant::now() < until && self.reader.current();
        Ok(MobileLearningPage {
            status: Status::Ready,
            valid_for_millis: if live { valid } else { 0 },
            result: Some(result),
            review: next.filter(|_| live).map(|state| {
                self.learning_control_review(Authority {
                    grant: grant_revision,
                    until,
                    state,
                })
            }),
        })
    }

    /// Keeps a confirmed change without an answer for its retry.
    fn learning_control_open(
        &self,
        started: Instant,
        status: Status,
        open: Authority,
    ) -> MobileLearningPage {
        let sent = matches!(open.state, Bound::Open { sent: true, .. });
        let valid = if sent {
            0
        } else {
            unsent_millis(open.until, started, Instant::now())
        };
        MobileLearningPage {
            valid_for_millis: valid,
            review: (sent || valid > 0).then(|| self.learning_control_review(open)),
            ..MobileLearningPage::missing(status)
        }
    }

    fn learning_control_review(&self, page: Authority) -> Arc<MobileLearningReview> {
        Arc::new(MobileLearningReview {
            reader: Arc::downgrade(&self.reader),
            page: Mutex::new(Some(page)),
        })
    }
}

#[cfg(feature = "onion")]
const LEARNED_VALUES: [AssistantLearnedValue; 11] = [
    AssistantLearnedValue::Concise,
    AssistantLearnedValue::Detailed,
    AssistantLearnedValue::Conversational,
    AssistantLearnedValue::Formal,
    AssistantLearnedValue::Music,
    AssistantLearnedValue::Science,
    AssistantLearnedValue::Literature,
    AssistantLearnedValue::Art,
    AssistantLearnedValue::VerifiedCheckpoint,
    AssistantLearnedValue::EvidenceFirst,
    AssistantLearnedValue::AttemptAware,
];

#[cfg(feature = "onion")]
fn learned_value(wanted: MobilePersonaLearnedValue) -> Option<AssistantLearnedValue> {
    LEARNED_VALUES
        .into_iter()
        .find(|value| MobilePersonaLearnedValue::from(*value) == wanted)
}

#[cfg(feature = "onion")]
macro_rules! projection {
    ($from:ident, $to:ident, $($variant:ident),+) => {
        impl From<$from> for $to {
            fn from(item: $from) -> Self {
                match item { $($from::$variant => Self::$variant),+ }
            }
        }
    };
}

#[cfg(feature = "onion")]
projection!(
    AssistantLearnedField,
    MobileLearnedField,
    CommunicationStyle,
    Interests,
    SelfDescription,
    WorkingStyle
);
#[cfg(feature = "onion")]
projection!(
    MobileLearnedField,
    AssistantLearnedField,
    CommunicationStyle,
    Interests,
    SelfDescription,
    WorkingStyle
);
#[cfg(feature = "onion")]
projection!(
    AssistantLearningMode,
    MobileLearningMode,
    Manual,
    Propose,
    Automatic
);
#[cfg(feature = "onion")]
projection!(
    AssistantLearningSource,
    MobileLearningSource,
    OwnerMessages,
    VerifiedWork
);
#[cfg(feature = "onion")]
projection!(
    AssistantSensitivity,
    MobileSensitivity,
    Unspecified,
    Normal,
    Sensitive
);
#[cfg(feature = "onion")]
projection!(
    AssistantLearningActivityState,
    MobileLearningActivityState,
    Running,
    Completed,
    NoChange,
    Blocked,
    Failed
);
#[cfg(feature = "onion")]
projection!(
    AssistantLearningActivityReason,
    MobileLearningActivityReason,
    Rejected,
    Inconclusive,
    ModelDeclined,
    ModelUnavailable,
    BudgetUsed,
    Expired,
    Pinned,
    NotRemembered
);
#[cfg(feature = "onion")]
projection!(
    AssistantLearningRefusal,
    MobileLearningRefusal,
    NotPermitted,
    OwnerSet,
    Pinned,
    Paused,
    OutsideTime,
    NotSupported,
    NotShareable,
    SourceExcluded,
    NoDestination,
    DestinationChanged
);
#[cfg(feature = "onion")]
projection!(
    AssistantLearningNoteState,
    MobileLearningNoteState,
    Proposed,
    Active
);
#[cfg(feature = "onion")]
projection!(
    AssistantLearningNoteAssertion,
    MobileLearningNoteAssertion,
    Stated,
    Observed,
    Guess
);
#[cfg(feature = "onion")]
projection!(
    AssistantLearningNoteSource,
    MobileLearningNoteSource,
    OwnerEntry,
    OwnerMessage,
    VerifiedWork
);
#[cfg(feature = "onion")]
projection!(
    AssistantLearningConfidence,
    MobileLearningConfidence,
    Low,
    Medium,
    High
);
#[cfg(feature = "onion")]
projection!(
    AssistantLearningCopyState,
    MobileLearningCopyState,
    Current,
    SourceChanged
);

#[cfg(feature = "onion")]
impl From<AssistantLearningDestination> for MobileLearningDestination {
    fn from(item: AssistantLearningDestination) -> Self {
        Self {
            space: item.space,
            until: item.until.map(|time| time.to_string()),
            readers: item
                .readers
                .iter()
                .map(|instance| instance.as_str().to_owned())
                .collect(),
            reader_count: item.reader_count.into(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantLearningReader> for MobileLearningReader {
    fn from(item: AssistantLearningReader) -> Self {
        Self {
            instance: item.instance.as_str().to_owned(),
            state: item.state.into(),
            provider: item.provider,
            model: item.model,
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantLearningEvidence> for MobileLearningEvidence {
    fn from(item: &AssistantLearningEvidence) -> Self {
        Self {
            source: item.source.into(),
            observed_at: item.observed_at.map(|time| time.to_string()),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantLearningFieldRow> for MobileLearningFieldRow {
    fn from(item: AssistantLearningFieldRow) -> Self {
        Self {
            field: item.field.into(),
            ceiling: item.ceiling.into(),
            owner_set: item.owner_set,
            pinned: item.pinned,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantLearningActivityRow> for MobileLearningActivityRow {
    fn from(item: AssistantLearningActivityRow) -> Self {
        Self {
            field: item.slot.field.into(),
            scope: item.slot.scope.into(),
            state: item.state.into(),
            reason: item.reason.map(Into::into),
            evidence: item.evidence.as_ref().map(Into::into),
            checked_at: item.checked_at.map(|time| time.to_string()),
            before: item.before,
            after: item.after,
            receipt: item.receipt.map(|receipt| receipt.to_string()),
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use AssistantLearningControlAction as Action;
    use AssistantLearningControlChange as Change;
    use MobileLearningCommand as Command;
    use serde_json::{Value, json};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const CHECKED: &str = "2026-01-02T10:00:00Z";

    /// Two owner fields with a value each. Only the style has a permission.
    fn status() -> Value {
        json!({
            "kind": "status", "paused": false, "pending": 2,
            "fields": [
                {"field": "communication_style", "ceiling": "propose",
                 "owner_set": false, "pinned": false},
                {"field": "interests", "ceiling": "automatic",
                 "owner_set": false, "pinned": false},
                {"field": "working_style", "ceiling": "propose",
                 "owner_set": false, "pinned": false},
            ],
            "slots": [
                {"slot": {"field": "communication_style", "scope": "instance"},
                 "mode": "propose", "incomplete": false,
                 "policy": {"sources": ["owner_messages"], "interval_seconds": 60,
                            "remaining": 8, "expires_at": "2026-01-04T10:00:00Z",
                            "allow_model": false, "allow_remote_review": true}},
                {"slot": {"field": "working_style", "scope": "plan"},
                 "mode": "propose", "incomplete": true,
                 "last_check": "2026-01-02T09:00:00Z",
                 "policy": {"sources": ["verified_work"], "interval_seconds": 60,
                            "remaining": 8, "expires_at": "2026-01-04T10:00:00Z",
                            "allow_model": false, "allow_remote_review": false}},
            ],
            "preferences": [
                {"slot": {"field": "communication_style", "scope": "instance"},
                 "value": "concise", "reference": "ab".repeat(32), "explicit": true,
                 "sensitivity": "unspecified"},
                {"slot": {"field": "interests", "scope": "instance"},
                 "value": "music", "reference": "cd".repeat(32), "explicit": false,
                 "sensitivity": "sensitive", "evidence": {"source": "owner_messages"}},
            ],
            "conversation": {"remember": true},
        })
    }

    fn source(writable: bool) -> Result<Source, jiff::Error> {
        Ok(Source {
            generation: 3,
            persona_revision: 7,
            checked_at: CHECKED.parse()?,
            writable,
        })
    }

    type Projected = (MobileLearningResult, Option<Bound>);

    fn projected_in(
        value: Value,
        writable: bool,
        thread: Option<&str>,
    ) -> Result<Projected, Box<dyn std::error::Error>> {
        project(
            serde_json::from_value(value)?,
            source(writable)?,
            Before::Conversation(thread.map(AssistantThreadId::parse).transpose()?),
        )
        .map_err(|status| format!("{status:?}").into())
    }

    fn projected(value: Value, writable: bool) -> Result<Projected, Box<dyn std::error::Error>> {
        projected_in(value, writable, None)
    }

    fn view(value: Value) -> Result<Bound, Box<dyn std::error::Error>> {
        projected(value, true)?.1.ok_or_else(|| "no view".into())
    }

    fn shown_rows(value: Value) -> Result<Vec<MobileLearningRow>, Box<dyn std::error::Error>> {
        match projected(value, true)?.0 {
            MobileLearningResult::View { rows, .. } => Ok(rows),
            _ => Err("no view".into()),
        }
    }

    fn attempt() -> Attempt {
        Attempt {
            expected: 3,
            change: Change::Pause {},
            review: "cd".repeat(32),
            review_until: Timestamp::UNIX_EPOCH,
            request_id: "request-1".into(),
        }
    }

    fn stops(state: Bound, command: Command, status: Status) -> bool {
        matches!(state.step(command), Err(found) if found == status)
    }

    fn refreshes(state: Bound, command: Command) -> bool {
        stops(state, command, Status::RefreshRequired)
    }

    fn limit_to(remaining: Option<u16>, seconds: Option<u32>, end: Option<u32>) -> Command {
        Command::Limit {
            index: 0,
            remaining,
            interval_seconds: seconds,
            ends_in_seconds: end,
        }
    }

    #[test]
    fn each_page_permits_only_its_own_steps() -> TestResult {
        assert!(matches!(
            view(status())?.step(Command::Activity),
            Ok(Step::Read(Action::Activity {
                offset: 0,
                expected: None
            }))
        ));
        assert!(matches!(
            view(status())?.step(Command::Remember { remember: false }),
            Ok(Step::Preview(Proposal {
                expected: 3,
                change: Change::Conversation {
                    thread: None,
                    remember: false
                },
                shown: MobileLearningChange::Remember { remember: false },
            }))
        ));
        for command in [
            Command::Load { thread: None },
            Command::More,
            Command::Confirm,
            Command::Retry,
            Command::Forget { index: 9 },
            // The value of the interests has no reported slot.
            Command::Manual { index: 2 },
            Command::Correct {
                index: 2,
                value: MobilePersonaLearnedValue::Art,
            },
            // A work field has no value here and cannot be limited.
            Command::Forget { index: 1 },
            Command::Limit {
                index: 1,
                remaining: Some(1),
                interval_seconds: None,
                ends_in_seconds: None,
            },
        ] {
            assert!(refreshes(view(status())?, command));
        }

        let activity = |next| Bound::Activity { expected: 3, next };
        assert!(matches!(
            activity(Some(32)).step(Command::More),
            Ok(Step::Read(Action::Activity {
                offset: 32,
                expected: Some(3)
            }))
        ));
        assert!(refreshes(activity(None), Command::More));
        assert!(refreshes(activity(Some(32)), Command::Pause));

        for command in [
            Command::Retry,
            Command::Load { thread: None },
            Command::Resume,
        ] {
            assert!(refreshes(Bound::Reviewed(attempt()), command));
        }
        for command in [Command::Confirm, Command::Load { thread: None }] {
            let open = Bound::Open {
                attempt: attempt(),
                sent: true,
            };
            assert!(refreshes(open, command));
        }
        Ok(())
    }

    #[test]
    fn a_device_that_may_only_read_can_preview_nothing() -> TestResult {
        let (shown, next) = projected(status(), false)?;
        let MobileLearningResult::View {
            writable: false,
            rows,
            ..
        } = shown
        else {
            return Err("no view".into());
        };
        assert!(rows.iter().all(|row| !row.limitable && !row.correctable));
        let next = next.ok_or("no page")?;
        for command in [
            Command::Pause,
            Command::Forget { index: 0 },
            Command::Remember { remember: false },
        ] {
            assert!(stops(next.clone(), command, Status::Denied));
        }
        assert!(next.step(Command::Activity).is_ok());
        Ok(())
    }

    #[test]
    fn a_retry_repeats_the_confirmed_request_exactly() -> TestResult {
        let Ok(Step::Write { attempt, sent }) = Bound::Reviewed(attempt()).step(Command::Confirm)
        else {
            return Err("no change".into());
        };
        assert!(!sent);
        let first = attempt.action();
        assert!(matches!(
            &first,
            Action::Apply { request_id, .. } if request_id == "request-1"
        ));
        let open = Bound::Open {
            attempt,
            sent: true,
        };
        let Ok(Step::Write { attempt, sent }) = open.step(Command::Retry) else {
            return Err("no retry".into());
        };
        assert!(sent && attempt.action() == first);
        Ok(())
    }

    #[test]
    fn a_change_is_taken_once_and_a_read_page_stays() -> TestResult {
        let review = |state| MobileLearningReview {
            reader: Weak::new(),
            page: Mutex::new(Some(Authority {
                grant: NonZeroU64::MIN,
                until: Instant::now(),
                state,
            })),
        };
        let page = review(view(status())?);
        assert!(page.open().is_some() && page.open().is_some());
        for state in [
            Bound::Reviewed(attempt()),
            Bound::Open {
                attempt: attempt(),
                sent: true,
            },
        ] {
            let single = review(state);
            assert!(single.open().is_some() && single.open().is_none());
        }
        Ok(())
    }

    #[test]
    fn a_possibly_sent_change_stays_open_whatever_a_retry_reports() -> TestResult {
        for status in [
            Status::Unsupported,
            Status::Denied,
            Status::Revoked,
            Status::Busy,
            Status::Unavailable,
            Status::RefreshRequired,
            Status::Unconfirmed,
        ] {
            assert_eq!(lost(status, true), Status::Unconfirmed);
        }
        for status in [Status::Denied, Status::Revoked, Status::Busy] {
            assert_eq!(lost(status, false), Status::Unconfirmed);
        }
        for status in [
            Status::Unsupported,
            Status::Unavailable,
            Status::RefreshRequired,
        ] {
            assert_eq!(lost(status, false), status);
        }
        let protected = serde_json::from_value(json!({"kind": "protected"}))?;
        assert!(settles(&protected, false) && !settles(&protected, true));
        let started = Instant::now();
        let until = started + Duration::from_secs(80);
        let failed = started + Duration::from_secs(40);
        assert_eq!(unsent_millis(until, started, failed), 80_000);
        assert_eq!(unsent_millis(until, started, until), 0);
        Ok(())
    }

    #[test]
    fn only_the_first_read_can_tell_that_the_host_has_no_control() {
        assert_eq!(refused_read(Status::Denied, true), Status::Unsupported);
        assert_eq!(refused_read(Status::Denied, false), Status::Denied);
        assert_eq!(refused_read(Status::Revoked, true), Status::Unavailable);
        assert_eq!(
            refused_read(Status::Revoked, false),
            Status::RefreshRequired
        );
    }

    #[test]
    fn unknown_stays_unknown() -> TestResult {
        let mut value = status();
        value
            .as_object_mut()
            .ok_or("status")?
            .remove("conversation");
        let (shown, _) = projected(value, true)?;
        let MobileLearningResult::View {
            remembered: None,
            pending: 2,
            persona_revision: 7,
            rows,
            ..
        } = shown
        else {
            return Err("no view".into());
        };
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].last_check, None);
        let style = rows[0].learned.as_ref().ok_or("style")?;
        assert_eq!(style.sensitivity, MobileSensitivity::Unspecified);
        assert_eq!((&style.evidence, &style.valid_until), (&None, &None));
        assert!(rows[1].incomplete && rows[1].last_check.is_some());
        // The host reported this value without its slot.
        assert_eq!(rows[2].field, MobileLearnedField::Interests);
        assert_eq!(rows[2].mode, None);
        let evidence = rows[2]
            .learned
            .as_ref()
            .and_then(|learned| learned.evidence.as_ref())
            .ok_or("evidence")?;
        assert_eq!(evidence.observed_at, None);
        Ok(())
    }

    #[test]
    fn a_switch_names_the_conversation_of_its_view() -> TestResult {
        let named = projected_in(status(), true, Some("thread-1"))?
            .1
            .ok_or("no view")?;
        assert!(matches!(
            named.step(Command::Remember { remember: false }),
            Ok(Step::Preview(Proposal {
                change: Change::Conversation {
                    thread: Some(thread),
                    remember: false
                },
                shown: MobileLearningChange::Remember { remember: false },
                ..
            })) if thread.as_str() == "thread-1"
        ));

        let id = format!("project-{}", "ab".repeat(32));
        let project = projected_in(status(), true, Some(id.as_str()))?
            .1
            .ok_or("no view")?;
        for remember in [false, true] {
            assert!(stops(
                project.clone(),
                Command::Remember { remember },
                Status::Denied
            ));
        }
        assert!(project.clone().step(Command::Activity).is_ok());
        assert!(project.step(Command::Pause).is_ok());
        Ok(())
    }

    #[test]
    fn an_unknown_switch_of_a_named_conversation_hides_no_correction() -> TestResult {
        let mut value = status();
        value
            .as_object_mut()
            .ok_or("status")?
            .remove("conversation");
        let (shown, _) = projected_in(value, true, Some("thread-1"))?;
        let MobileLearningResult::View {
            remembered: None,
            rows,
            ..
        } = shown
        else {
            return Err("no view".into());
        };
        assert!(rows[0].correctable);
        Ok(())
    }

    #[test]
    fn a_status_answers_only_the_question_for_a_status() -> TestResult {
        let answer = project(
            serde_json::from_value(status())?,
            source(true)?,
            Before::Nothing,
        );
        assert!(matches!(answer, Err(Status::Unavailable)));
        Ok(())
    }

    #[test]
    fn a_limit_is_only_ever_narrower() -> TestResult {
        for wrong in [
            limit_to(None, None, None),
            limit_to(Some(8), None, None),
            limit_to(Some(9), None, None),
            limit_to(Some(0), None, None),
            limit_to(None, Some(60), None),
            limit_to(None, None, Some(0)),
            limit_to(None, None, Some(2 * 86_400)),
            limit_to(Some(4), None, Some(7 * 86_400)),
        ] {
            assert!(stops(view(status())?, wrong, Status::Denied));
        }
        let Ok(Step::Preview(proposal)) =
            view(status())?.step(limit_to(Some(4), None, Some(3_600)))
        else {
            return Err("no preview".into());
        };
        let Change::Configure {
            mode: AssistantLearningMode::Propose,
            interval_seconds: 60,
            budget: 4,
            expires_at,
            allow_model: false,
            allow_remote_review: true,
            ..
        } = proposal.change
        else {
            return Err("no limit".into());
        };
        assert_eq!(expires_at, "2026-01-02T11:00:00Z".parse::<Timestamp>()?);
        // The review shows both sides of exactly this change.
        assert!(matches!(
            proposal.shown,
            MobileLearningChange::Limit {
                remaining_before: 8,
                remaining: 4,
                interval_before: 60,
                interval_seconds: 60,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn an_end_by_withdrawal_stays_exact_when_another_limit_changes() -> TestResult {
        let mut value = status();
        value["slots"][0]["policy"]["expires_at"] = json!(Timestamp::MAX);
        let Ok(Step::Preview(proposal)) = view(value)?.step(limit_to(Some(1), None, None)) else {
            return Err("no preview".into());
        };
        assert!(matches!(
            proposal.change,
            Change::Configure { expires_at, .. } if expires_at == Timestamp::MAX
        ));
        Ok(())
    }

    #[test]
    fn a_correction_needs_every_known_condition() -> TestResult {
        let rows = shown_rows(status())?;
        assert!(rows[0].limitable && rows[0].correctable);
        assert!(!rows[1].limitable && !rows[1].correctable);
        assert!(!rows[2].limitable && !rows[2].correctable);
        let correct = Command::Correct {
            index: 0,
            value: MobilePersonaLearnedValue::Formal,
        };
        let Ok(Step::Preview(Proposal {
            change: Change::Correct {
                value, replaces, ..
            },
            shown,
            ..
        })) = view(status())?.step(correct.clone())
        else {
            return Err("no correction".into());
        };
        assert_eq!(value, AssistantLearnedValue::Formal);
        assert_eq!(replaces.to_string(), "ab".repeat(32));
        assert!(matches!(
            shown,
            MobileLearningChange::Correct {
                before: MobilePersonaLearnedValue::Concise,
                after: MobilePersonaLearnedValue::Formal,
                ..
            }
        ));
        for (path, wrong) in [
            ("/conversation", Value::Null),
            ("/conversation/remember", json!(false)),
            ("/paused", json!(true)),
            ("/fields/0/pinned", json!(true)),
            ("/fields/0/owner_set", json!(true)),
            ("/fields/0/ceiling", json!("manual")),
            ("/slots/0/policy/remaining", json!(0)),
            ("/slots/0/policy/allow_remote_review", json!(false)),
            ("/slots/0/policy/expires_at", json!(CHECKED)),
        ] {
            let mut value = status();
            *value.pointer_mut(path).ok_or(path)? = wrong;
            assert!(!shown_rows(value.clone())?[0].correctable, "{path}");
            assert!(refreshes(view(value)?, correct.clone()), "{path}");
        }
        Ok(())
    }

    #[test]
    fn every_learned_value_can_be_named_again() {
        for value in LEARNED_VALUES {
            assert_eq!(learned_value(value.into()), Some(value));
        }
    }

    #[test]
    fn a_review_shows_exactly_what_is_sent() -> TestResult {
        let review = json!({
            "kind": "review", "review": "cd".repeat(32), "review_until": CHECKED,
            "discards": 2, "preferences_removed": 1,
        });
        for (command, narrows) in [
            (Command::Forget { index: 0 }, true),
            (Command::Resume, false),
        ] {
            let Ok(Step::Preview(proposal)) = view(status())?.step(command) else {
                return Err("no preview".into());
            };
            let sent = proposal.change.clone();
            let echo = proposal.shown.clone();
            let result = serde_json::from_value(review.clone())?;
            let Ok((
                MobileLearningResult::Review {
                    change,
                    narrows: shown,
                    discards: 2,
                    values_removed: 1,
                },
                Some(Bound::Reviewed(attempt)),
            )) = project(result, source(true)?, Before::Proposal(proposal))
            else {
                return Err("no review".into());
            };
            assert!(change == echo && attempt.change == sent);
            assert_eq!((shown, attempt.expected), (narrows, 3));
        }
        Ok(())
    }

    fn notes(shareable: [bool; 2]) -> Value {
        let row = |id: &str, shareable: bool| {
            json!({
                "id": id.repeat(32), "field": "lessons_learned", "text": format!("Lesson {id}"),
                "reason": "Seen twice", "sources": ["verified_work"], "assertion": "observed",
                "scope": "instance", "expired": false, "sensitivity": "normal",
                "for_model": false, "state": "active", "shareable": shareable,
            })
        };
        json!({"kind": "notes", "next_offset": 2,
               "rows": [row("a1", shareable[0]), row("a2", shareable[1])]})
    }

    fn sharing(first: bool) -> Value {
        json!({
            "kind": "sharing", "next_offset": 1,
            "destinations": if first {
                json!([{"space": "team", "readers": ["second-uia"], "reader_count": 9}])
            } else {
                json!([])
            },
            "copies": [{"space": "team", "fact": "lesson-1", "revision": 4,
                        "updated": CHECKED, "state": "source_changed"}],
        })
    }

    fn follow(
        state: Bound,
        command: Command,
        answer: Value,
    ) -> Result<Projected, Box<dyn std::error::Error>> {
        let Ok(Step::Follow { kept, .. }) = state.step(command) else {
            return Err("no following page".into());
        };
        project(
            serde_json::from_value(answer)?,
            source(true)?,
            Before::Page(kept),
        )
        .map_err(|status| format!("{status:?}").into())
    }

    fn share_review() -> Value {
        json!({
            "kind": "share_review", "review": "cd".repeat(32), "review_until": CHECKED,
            "space": "team", "text": "Lesson a2",
            "readers": [{"instance": "second-uia", "state": "active",
                         "provider": "local", "model": "small"},
                        {"instance": "third-uia", "state": "paused"}],
            "sources": ["verified_work"], "replaces": true, "duplicate": false,
        })
    }

    #[test]
    fn a_share_names_only_a_shown_note_and_a_reported_destination() -> TestResult {
        assert!(matches!(
            view(status())?.step(Command::Notes),
            Ok(Step::Read(Action::Notes {
                offset: 0,
                expected: None
            }))
        ));
        let page = projected(notes([false, true]), true)?.1.ok_or("no notes")?;
        assert!(matches!(
            page.clone().step(Command::MoreNotes),
            Ok(Step::Read(Action::Notes {
                offset: 2,
                expected: Some(3)
            }))
        ));
        let share = |note, destination| Command::Share {
            note,
            destination,
            text: None,
        };
        // The notes alone name no destination.
        assert!(refreshes(page.clone(), share(1, 0)));
        let both = follow(page, Command::Sharing, sharing(true))?
            .1
            .ok_or("no sharing")?;
        for (note, destination) in [(0, 0), (2, 0), (1, 1)] {
            assert!(refreshes(both.clone(), share(note, destination)));
        }
        // Later copies keep the notes and the destinations of the first page.
        let later = follow(both, Command::MoreCopies, sharing(false))?
            .1
            .ok_or("no copies")?;
        let Ok(Step::PreviewShare {
            expected: 3,
            change: Change::Share { note, space, text },
        }) = later.clone().step(share(1, 0))
        else {
            return Err("no share".into());
        };
        assert_eq!(note.to_string(), "a2".repeat(32));
        assert!(space == "team" && text.is_none());
        assert!(matches!(
            later.clone().step(Command::Unshare { index: 0 }),
            Ok(Step::PreviewShare {
                expected: 3,
                change: Change::Unshare { revision: 4, .. },
            })
        ));
        for command in [
            Command::Unshare { index: 1 },
            Command::Pause,
            Command::Notes,
            Command::Confirm,
        ] {
            assert!(refreshes(later.clone(), command));
        }

        // Without a notes page only a copy can be named.
        let copies = follow(view(status())?, Command::Sharing, sharing(true))?
            .1
            .ok_or("no sharing")?;
        assert!(refreshes(copies.clone(), share(0, 0)));
        assert!(copies.step(Command::Unshare { index: 0 }).is_ok());
        Ok(())
    }

    #[test]
    fn a_device_that_may_only_read_shares_nothing() -> TestResult {
        let (shown, next) = projected(notes([true, true]), false)?;
        let MobileLearningResult::Notes { rows, more: true } = shown else {
            return Err("no notes".into());
        };
        assert!(rows.iter().all(|row| !row.shareable));
        let Some(Bound::Notes(notes)) = next else {
            return Err("no page".into());
        };
        assert!(notes.rows.iter().all(|(_, shareable)| !shareable));
        let (shown, next) = project(
            serde_json::from_value(sharing(true))?,
            source(false)?,
            Before::Page(Kept::default()),
        )
        .map_err(|status| format!("{status:?}"))?;
        assert!(matches!(
            shown,
            MobileLearningResult::Sharing { copies, .. } if copies.iter().all(|row| !row.removable)
        ));
        assert!(stops(
            next.ok_or("no page")?,
            Command::Unshare { index: 0 },
            Status::Denied
        ));
        Ok(())
    }

    #[test]
    fn a_share_review_shows_the_text_and_every_reader_and_is_sent_as_it_is() -> TestResult {
        for (change, shares) in [
            (
                Change::Share {
                    note: ContentDigest::of(b"note"),
                    space: "team".into(),
                    text: Some("Lesson a2".into()),
                },
                true,
            ),
            (
                Change::Unshare {
                    space: "team".into(),
                    fact: "lesson-1".into(),
                    revision: 4,
                },
                false,
            ),
        ] {
            let before = || Before::Change {
                expected: 3,
                change: change.clone(),
            };
            let Ok((
                MobileLearningResult::ShareReview {
                    shares: shown,
                    text: Some(text),
                    readers,
                    replaces: true,
                    duplicate: false,
                    ..
                },
                Some(Bound::Reviewed(attempt)),
            )) = project(
                serde_json::from_value(share_review())?,
                source(true)?,
                before(),
            )
            else {
                return Err("no review".into());
            };
            assert!(shown == shares && text == "Lesson a2");
            assert_eq!(readers.len(), 2);
            assert!(readers[1].state == MobileSharedMemoryState::Paused);
            assert!(readers[1].provider.is_none() && readers[1].model.is_none());
            assert!(attempt.change == change);
            let first = attempt.action();
            let open = Bound::Open {
                attempt,
                sent: true,
            };
            let Ok(Step::Write { attempt, .. }) = open.step(Command::Retry) else {
                return Err("no retry".into());
            };
            assert!(attempt.action() == first);
            let shared = json!({"kind": "shared", "revision": 5,
                                "receipt": "ef".repeat(32), "replayed": true});
            assert!(matches!(
                project(serde_json::from_value(shared)?, source(true)?, before()),
                Ok((
                    MobileLearningResult::Shared {
                        replayed: true,
                        shares: found,
                        ..
                    },
                    None
                )) if found == shares
            ));
        }
        // An answer that belongs to no share is not shown as one.
        assert!(projected(share_review(), true).is_err());
        assert!(projected(sharing(true), true).is_err());
        Ok(())
    }

    #[test]
    fn a_reader_state_and_an_unreadable_copy_stay_exact() -> TestResult {
        let (shown, _) = follow(view(status())?, Command::Sharing, sharing(true))?;
        let MobileLearningResult::Sharing {
            destinations,
            copies,
            more: true,
        } = shown
        else {
            return Err("no sharing".into());
        };
        assert_eq!(destinations[0].reader_count, 9);
        assert!(destinations[0].until.is_none() && copies[0].text.is_none());
        assert_eq!(copies[0].state, MobileLearningCopyState::SourceChanged);
        Ok(())
    }
}
