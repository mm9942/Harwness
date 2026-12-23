//! Identity and personality of the assistant. The owner reads the values,
//! previews a change and confirms exactly that preview. The app names a stored
//! revision only by its position on one page and never supplies a revision, a
//! review token or a request ID. The right to edit is given only on the host.

use super::super::{MobileLearningScope, MobilePersonalUiaSettingsStatus as Status};
use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaReader, valid_interval},
    harw_protocol::uia::{
        ASSISTANT_PERSONA_DOCUMENT_BYTES, AssistantCapability, AssistantLearnedField,
        AssistantLearnedValue, AssistantPermissionsRequest, AssistantPersonaAge,
        AssistantPersonaAnniversary, AssistantPersonaChange, AssistantPersonaDifference,
        AssistantPersonaDocument, AssistantPersonaEdit, AssistantPersonaEditorAction,
        AssistantPersonaEditorReply, AssistantPersonaEditorRequest, AssistantPersonaEditorResult,
        AssistantPersonaField, AssistantPersonaFieldEdit, AssistantPersonaFieldRow,
        AssistantPersonaHistoryRow, AssistantPersonaInitiative, AssistantPersonaLeapDay,
        AssistantPersonaLearnedDifference, AssistantPersonaLearning, AssistantPersonaLearningMode,
        AssistantPersonaMonthDay, AssistantPersonaOrigin, AssistantPersonaRefusal,
        AssistantPersonaSource, AssistantPersonaUnmapped, AssistantPersonaValue,
    },
    harw_types::SessionId,
    jiff::{Timestamp, civil::Date},
    std::{
        num::NonZeroU64,
        sync::{Mutex, Weak},
        time::{Duration, Instant},
    },
};

/// Longest display of one answer without a new read.
#[cfg(feature = "onion")]
const LEASE_MILLIS: u64 = 90_000;

/// Only the conversation right counts here. The right to edit is known only to
/// the host, and an older host is noticed only on the first read.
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
pub enum MobilePersonaField {
    Name,
    SelfDescription,
    Gender,
    Pronouns,
    FormOfAddress,
    UserFormOfAddress,
    Language,
    Age,
    Traits,
    Humor,
    CommunicationStyle,
    WorkingStyle,
    Interests,
    RelationshipStyle,
    Initiative,
    Anniversary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonaInitiative {
    Reactive,
    Proactive,
}

/// Only a wish. Each reminder still needs its own reviewed schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonaAnniversary {
    Off,
    Notify,
}

/// Day on which a 29 February birthday counts in a common year.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonaLeapDay {
    /// 28 February.
    February,
    /// 1 March.
    March,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonaMonthDay {
    pub month: u8,
    pub day: u8,
}

/// Fictional age of the persona, never the creation time of the assistant.
/// Each date is written as YYYY-MM-DD.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonaAge {
    /// Explicitly without an age.
    Unspecified,
    Fixed {
        years: u16,
    },
    BirthDate {
        birth_date: String,
        time_zone: String,
        leap_day: MobilePersonaLeapDay,
    },
    Anchored {
        years: u16,
        as_of: String,
        /// None means the anniversary of `as_of`.
        birthday: Option<MobilePersonaMonthDay>,
        time_zone: String,
        leap_day: MobilePersonaLeapDay,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonaValue {
    Text {
        text: String,
    },
    /// An empty list is a value of its own: none on purpose.
    Labels {
        labels: Vec<String>,
    },
    Age {
        age: MobilePersonaAge,
    },
    Initiative {
        initiative: MobilePersonaInitiative,
    },
    Anniversary {
        anniversary: MobilePersonaAnniversary,
    },
}

/// A field without an edit keeps its current value.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonaEdit {
    pub field: MobilePersonaField,
    /// None uses the installed value again.
    pub value: Option<MobilePersonaValue>,
}

/// Where the shown value of a field comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonaOrigin {
    Unset,
    Inherited,
    Owner,
    Learned,
}

/// One effective field. A missing row means that this host cannot edit the
/// field, which is different from an unset field.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonaRow {
    pub field: MobilePersonaField,
    /// Reply language of this value. None is the general value. Both are
    /// separate rows, and only the general one can be edited here.
    pub language: Option<String>,
    pub origin: MobilePersonaOrigin,
    /// None exactly for an unset field.
    pub value: Option<MobilePersonaValue>,
}

/// None means that the owner set no value on that side.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonaDifference {
    pub field: MobilePersonaField,
    /// Reply language of the changed value. None is the general value.
    pub language: Option<String>,
    pub previous: Option<MobilePersonaValue>,
    pub current: Option<MobilePersonaValue>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonaLearnedValue {
    Concise,
    Detailed,
    Conversational,
    Formal,
    Music,
    Science,
    Literature,
    Art,
    VerifiedCheckpoint,
    EvidenceFirst,
    AttemptAware,
}

/// None means that no learned value was active on that side.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonaLearnedDifference {
    pub field: MobilePersonaField,
    pub scope: MobileLearningScope,
    pub previous: Option<MobilePersonaLearnedValue>,
    pub current: Option<MobilePersonaLearnedValue>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonaSource {
    Installed,
    OwnerEdit,
    Learned,
    LearnedRemoved,
    Restore,
    Import,
    /// An older entry does not record its source.
    Unknown,
}

/// One stored revision.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonaRevision {
    /// Zero is the installed original.
    pub revision: u64,
    pub source: MobilePersonaSource,
    pub restored: Option<u64>,
    /// None means that no time is recorded.
    pub recorded_at: Option<String>,
    pub receipt: Option<String>,
    pub changes: Vec<MobilePersonaDifference>,
    pub learned: Vec<MobilePersonaLearnedDifference>,
    /// A learned value was forgotten. It is never shown here.
    pub learned_forgotten: bool,
    /// `Restore` with the position of this row can follow.
    pub restorable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonaDocument {
    Identity,
    Personality,
    User,
    Toml,
}

/// Imported text without a matching field. It is shown and never stored.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonaUnmapped {
    pub document: MobilePersonaDocument,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonaRefusal {
    InvalidValue,
    PrivateData,
    LooksLikeInstruction,
    AgeOutsideCalendar,
    UnsupportedImport,
    NotSupported,
    TooLarge,
}

/// How far the assistant may adapt itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonaLearningMode {
    Off,
    /// Every change waits for the owner.
    Proposals,
    /// The listed fields may also learn without a review. Each one still needs
    /// its own permission.
    Automatic,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonaLearningRule {
    pub mode: MobilePersonaLearningMode,
    /// Only with `Automatic`, and then never empty.
    pub automatic_fields: Vec<MobilePersonaField>,
}

/// Every step refers to the page of the passed review.
#[derive(Clone, uniffi::Enum)]
pub enum MobilePersonaCommand {
    /// The current values.
    Load,
    /// The newest revisions.
    History,
    /// The revisions before those of this history page.
    Older,
    Export,
    Preview {
        edits: Vec<MobilePersonaEdit>,
    },
    /// Previews one document. It stores nothing.
    Import {
        document: MobilePersonaDocument,
        bytes: Vec<u8>,
    },
    /// Previews the revision at this position of the history page.
    Restore {
        index: u32,
    },
    /// Previews the revision before the change that was just stored.
    Undo,
    /// Sends exactly the previewed change once.
    Confirm {
        /// Must be true if the review says that the new name becomes visible.
        share_name: bool,
    },
    /// Sends the same request again. The host never stores it twice.
    Retry,
    /// The learning rule and what can be chosen.
    Learning,
    /// Previews a learning rule from that page. None follows the installed
    /// definition again.
    ChooseLearning {
        choice: Option<MobilePersonaLearningRule>,
    },
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonaResult {
    View {
        revision: u64,
        fields: Vec<MobilePersonaRow>,
        /// Creation of the assistant, apart from the age. None means unknown.
        created_at: Option<String>,
        /// None means no age, or no age on the current local date.
        age_years: Option<u16>,
        next_anniversary: Option<String>,
        /// Present exactly if this device may only read. The owner runs it on
        /// the host. It is shown and never run here.
        release_command: Option<String>,
    },
    History {
        rows: Vec<MobilePersonaRevision>,
        more: bool,
    },
    Review {
        changes: Vec<MobilePersonaDifference>,
        learned: Vec<MobilePersonaLearnedDifference>,
        name_becomes_visible: bool,
        unmapped: Vec<MobilePersonaUnmapped>,
        unmapped_more: bool,
    },
    Applied {
        revision: u64,
        receipt: String,
        /// The same request had already been stored.
        replayed: bool,
    },
    /// The change has no effect. Nothing was stored.
    Unchanged,
    Exported {
        /// TOML in UTF-8, without learned values.
        document: Vec<u8>,
    },
    Refused {
        reason: MobilePersonaRefusal,
        field: Option<MobilePersonaField>,
    },
    /// The personality changed in the meantime. This request stored nothing.
    Changed,
    /// This device may only read.
    Protected,
    Learning {
        /// The choice of the owner. None follows the installed definition.
        chosen: Option<MobilePersonaLearningRule>,
        /// The rule of the installed definition.
        inherited: MobilePersonaLearningRule,
        /// False means that the definition forbids learning. No choice changes
        /// that.
        enabled: bool,
        /// Fields that an automatic choice can list.
        selectable: Vec<MobilePersonaField>,
        /// False if this device may only read.
        writable: bool,
    },
    /// Every automatic permission that was given before ends with this change.
    LearningReview {
        previous: MobilePersonaLearningRule,
        next: MobilePersonaLearningRule,
        /// The installed definition decides again.
        inherits: bool,
    },
}

/// Permission for the next step on one page. A preview and an open change are
/// single-use. Every other page can be used again until it expires.
#[derive(uniffi::Object)]
pub struct MobilePersonaReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

#[derive(uniffi::Record)]
pub struct MobilePersonaPage {
    pub status: Status,
    /// Zero for an open change that was possibly sent. Its retry never expires.
    pub valid_for_millis: u64,
    pub result: Option<MobilePersonaResult>,
    /// Absent if only a new read can follow.
    pub review: Option<Arc<MobilePersonaReview>>,
}

impl MobilePersonaPage {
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
    /// One step of the persona editor. Only `Load` starts without a review.
    /// Reads and previews can use the review of their page again, while
    /// `Confirm` and `Retry` consume it. After `Unconfirmed` the change may
    /// have been stored: only `Retry` with the returned review may follow. It
    /// sends the identical request, which the host never stores twice.
    pub async fn persona_editor(
        &self,
        command: MobilePersonaCommand,
        review: Option<Arc<MobilePersonaReview>>,
    ) -> MobilePersonaPage {
        #[cfg(feature = "onion")]
        {
            self.edit_persona(command, review).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (command, review);
            MobilePersonaPage::missing(Status::Unsupported)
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
    View {
        expected: u64,
    },
    History {
        expected: u64,
        /// One entry per displayed row in the same order.
        revisions: Vec<u64>,
        next: Option<u64>,
    },
    Applied {
        revision: u64,
    },
    Learning {
        expected: u64,
    },
    Reviewed(Attempt),
    /// A confirmed change without an answer.
    Open {
        attempt: Attempt,
        /// It possibly reached the host, so a retry only asks for its outcome.
        sent: bool,
    },
}

/// One change with everything its request needs. The host compares all of it,
/// so a retry must not differ in anything.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Attempt {
    expected: u64,
    change: AssistantPersonaChange,
    review: String,
    review_until: Timestamp,
    request_id: String,
    share_name: bool,
}

#[cfg(feature = "onion")]
impl Attempt {
    fn action(&self) -> AssistantPersonaEditorAction {
        AssistantPersonaEditorAction::Apply {
            expected: self.expected,
            change: self.change.clone(),
            review: self.review.clone(),
            review_until: self.review_until,
            request_id: self.request_id.clone(),
            share_name: self.share_name,
        }
    }
}

/// The exchange behind a command.
#[cfg(feature = "onion")]
enum Step {
    Read(AssistantPersonaEditorAction),
    Write { attempt: Attempt, sent: bool },
}

/// Why a command ends without an answer of the host.
#[cfg(feature = "onion")]
enum Stop {
    Status(Status),
    /// The values can never be accepted, so nothing was sent.
    Refused(MobilePersonaRefusal, Option<MobilePersonaField>),
}

#[cfg(feature = "onion")]
impl From<Status> for Stop {
    fn from(status: Status) -> Self {
        Self::Status(status)
    }
}

#[cfg(feature = "onion")]
impl From<Stop> for MobilePersonaPage {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::Status(status) => Self::missing(status),
            Stop::Refused(reason, field) => Self {
                result: Some(MobilePersonaResult::Refused { reason, field }),
                ..Self::missing(Status::Ready)
            },
        }
    }
}

#[cfg(feature = "onion")]
impl Bound {
    /// Only the page that offered a step can give it.
    fn step(self, command: MobilePersonaCommand) -> Result<Step, Stop> {
        use AssistantPersonaEditorAction as Action;
        use MobilePersonaCommand as Command;
        let action = match (self, command) {
            (Self::View { .. }, Command::History) => Action::History { before: None },
            (Self::View { .. }, Command::Export) => Action::Export {},
            (Self::View { expected }, Command::Preview { edits }) => Action::Preview {
                expected,
                change: AssistantPersonaChange::Edit {
                    fields: edits.into_iter().map(edit).collect::<Result<_, _>>()?,
                },
            },
            (Self::View { expected }, Command::Import { document, bytes }) => Action::Preview {
                expected,
                change: import(document, bytes)?,
            },
            (
                Self::History {
                    next: Some(before), ..
                },
                Command::Older,
            ) => Action::History {
                before: Some(before),
            },
            (
                Self::History {
                    expected,
                    revisions,
                    ..
                },
                Command::Restore { index },
            ) => {
                let revision = usize::try_from(index)
                    .ok()
                    .and_then(|index| revisions.get(index).copied())
                    .filter(|revision| *revision < expected)
                    .ok_or(Status::RefreshRequired)?;
                Action::Preview {
                    expected,
                    change: AssistantPersonaChange::Restore { revision },
                }
            }
            (Self::Applied { revision }, Command::Undo) => Action::Preview {
                expected: revision,
                change: AssistantPersonaChange::Restore {
                    revision: revision.checked_sub(1).ok_or(Status::RefreshRequired)?,
                },
            },
            (Self::View { .. }, Command::Learning) => Action::ShowLearning {},
            (Self::Learning { expected }, Command::ChooseLearning { choice }) => Action::Preview {
                expected,
                change: AssistantPersonaChange::Learning {
                    choice: choice.map(learning_rule).transpose()?,
                },
            },
            (Self::Reviewed(attempt), Command::Confirm { share_name }) => {
                return Ok(Step::Write {
                    attempt: Attempt {
                        share_name,
                        ..attempt
                    },
                    sent: false,
                });
            }
            (Self::Open { attempt, sent }, Command::Retry) => {
                return Ok(Step::Write { attempt, sent });
            }
            _ => return Err(Status::RefreshRequired.into()),
        };
        Ok(Step::Read(action))
    }
}

/// A date in exactly the form in which the host writes it.
#[cfg(feature = "onion")]
fn date(text: &str) -> Option<Date> {
    text.parse::<Date>()
        .ok()
        .filter(|date| date.to_string() == text)
}

/// None for an impossible date.
#[cfg(feature = "onion")]
fn age(age: MobilePersonaAge) -> Option<AssistantPersonaAge> {
    Some(match age {
        MobilePersonaAge::Unspecified => AssistantPersonaAge::Unspecified {},
        MobilePersonaAge::Fixed { years } => AssistantPersonaAge::Fixed { years },
        MobilePersonaAge::BirthDate {
            birth_date,
            time_zone,
            leap_day,
        } => AssistantPersonaAge::BirthDate {
            birth_date: date(&birth_date)?,
            time_zone,
            leap_day: leap_day.into(),
        },
        MobilePersonaAge::Anchored {
            years,
            as_of,
            birthday,
            time_zone,
            leap_day,
        } => AssistantPersonaAge::Anchored {
            years,
            as_of_local_date: date(&as_of)?,
            birthday: birthday.map(|day| AssistantPersonaMonthDay {
                month: day.month,
                day: day.day,
            }),
            time_zone,
            leap_day: leap_day.into(),
        },
    })
}

#[cfg(feature = "onion")]
fn edit(item: MobilePersonaEdit) -> Result<AssistantPersonaFieldEdit, Stop> {
    let value = match item.value {
        None => None,
        Some(MobilePersonaValue::Text { text }) => Some(AssistantPersonaValue::Text { text }),
        Some(MobilePersonaValue::Labels { labels }) => {
            Some(AssistantPersonaValue::Labels { labels })
        }
        Some(MobilePersonaValue::Age { age: value }) => Some(AssistantPersonaValue::Age {
            age: age(value).ok_or(Stop::Refused(
                MobilePersonaRefusal::InvalidValue,
                Some(MobilePersonaField::Age),
            ))?,
        }),
        Some(MobilePersonaValue::Initiative { initiative }) => {
            Some(AssistantPersonaValue::Initiative {
                initiative: initiative.into(),
            })
        }
        Some(MobilePersonaValue::Anniversary { anniversary }) => {
            Some(AssistantPersonaValue::Anniversary {
                anniversary: anniversary.into(),
            })
        }
    };
    Ok(AssistantPersonaFieldEdit {
        field: item.field.into(),
        edit: match value {
            None => AssistantPersonaEdit::Inherit {},
            Some(value) => AssistantPersonaEdit::Set { value },
        },
    })
}

/// Only two fields can ever learn without a review.
#[cfg(feature = "onion")]
fn learning_rule(rule: MobilePersonaLearningRule) -> Result<AssistantPersonaLearning, Stop> {
    let automatic_fields = rule
        .automatic_fields
        .into_iter()
        .map(|field| match field {
            MobilePersonaField::CommunicationStyle => Ok(AssistantLearnedField::CommunicationStyle),
            MobilePersonaField::Interests => Ok(AssistantLearnedField::Interests),
            field => Err(Stop::Refused(
                MobilePersonaRefusal::InvalidValue,
                Some(field),
            )),
        })
        .collect::<Result<_, _>>()?;
    Ok(AssistantPersonaLearning {
        mode: rule.mode.into(),
        automatic_fields,
    })
}

/// The host expects text without a byte order mark and with plain line ends.
#[cfg(feature = "onion")]
fn import(document: MobilePersonaDocument, bytes: Vec<u8>) -> Result<AssistantPersonaChange, Stop> {
    if bytes.len() > ASSISTANT_PERSONA_DOCUMENT_BYTES {
        return Err(Stop::Refused(MobilePersonaRefusal::TooLarge, None));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| Stop::Refused(MobilePersonaRefusal::UnsupportedImport, None))?;
    let text = text
        .strip_prefix('\u{feff}')
        .unwrap_or(&text)
        .replace("\r\n", "\n");
    let (mut identity, mut personality, mut user) = (None, None, None);
    match document {
        MobilePersonaDocument::Toml => return Ok(AssistantPersonaChange::ImportToml { text }),
        MobilePersonaDocument::Identity => identity = Some(text),
        MobilePersonaDocument::Personality => personality = Some(text),
        MobilePersonaDocument::User => user = Some(text),
    }
    Ok(AssistantPersonaChange::ImportMarkdown {
        identity,
        personality,
        user,
    })
}

/// Why a request that fails its own check is not sent. An edit names the first
/// field that cannot be accepted alone.
#[cfg(feature = "onion")]
fn invalid(request: &AssistantPersonaEditorRequest) -> Stop {
    let AssistantPersonaEditorAction::Preview { expected, change } = &request.action else {
        return Status::Denied.into();
    };
    match change {
        AssistantPersonaChange::Edit { fields } => {
            let field = fields
                .iter()
                .find(|edit| {
                    let mut single = request.clone();
                    single.action = AssistantPersonaEditorAction::Preview {
                        expected: *expected,
                        change: AssistantPersonaChange::Edit {
                            fields: vec![(*edit).clone()],
                        },
                    };
                    single.validate().is_err()
                })
                .map(|edit| edit.field.into());
            Stop::Refused(MobilePersonaRefusal::InvalidValue, field)
        }
        AssistantPersonaChange::ImportToml { .. }
        | AssistantPersonaChange::ImportMarkdown { .. } => {
            Stop::Refused(MobilePersonaRefusal::UnsupportedImport, None)
        }
        AssistantPersonaChange::Learning { .. } => {
            Stop::Refused(MobilePersonaRefusal::InvalidValue, None)
        }
        AssistantPersonaChange::Restore { .. } => Status::Denied.into(),
    }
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

/// The host can still refuse after it stored the change. An attempt that was
/// possibly sent before stays open, whatever its retry reports.
#[cfg(feature = "onion")]
fn lost(status: Status, sent: bool) -> Status {
    match status {
        _ if sent => Status::Unconfirmed,
        Status::Revoked | Status::Denied | Status::Busy => Status::Unconfirmed,
        status => status,
    }
}

/// The host answers `Protected` before it looks for a stored request, so that
/// says nothing about an attempt that was possibly sent before.
#[cfg(feature = "onion")]
fn settles(result: &AssistantPersonaEditorResult, sent: bool) -> bool {
    !(sent && matches!(result, AssistantPersonaEditorResult::Protected {}))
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

/// When a page ends. A review can end before its answer.
#[cfg(feature = "onion")]
fn ends(result: &AssistantPersonaEditorResult, expires_at: Timestamp) -> Timestamp {
    use AssistantPersonaEditorResult as Host;
    match result {
        Host::Review { review_until, .. } | Host::LearningReview { review_until, .. } => {
            expires_at.min(*review_until)
        }
        _ => expires_at,
    }
}

#[cfg(feature = "onion")]
fn reviewed(
    (expected, change): (u64, AssistantPersonaChange),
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
        share_name: false,
    })
}

/// What the page shows and what may follow it. The reply was already checked
/// against its request. `asked` is the change that was previewed or sent.
#[cfg(feature = "onion")]
fn project(
    result: AssistantPersonaEditorResult,
    current: u64,
    release_command: Option<String>,
    asked: Option<(u64, AssistantPersonaChange)>,
) -> Result<(MobilePersonaResult, Option<Bound>), Status> {
    use AssistantPersonaEditorResult as Host;
    use MobilePersonaResult as Shown;
    Ok(match result {
        Host::View {
            fields,
            created_at,
            age_years,
            next_anniversary,
        } => (
            Shown::View {
                revision: current,
                fields: fields.into_iter().map(Into::into).collect(),
                created_at: created_at.map(|time| time.to_string()),
                age_years,
                next_anniversary: next_anniversary.map(|date| date.to_string()),
                release_command,
            },
            Some(Bound::View { expected: current }),
        ),
        Host::History { rows, next_before } => {
            let writable = release_command.is_none();
            let next = Bound::History {
                expected: current,
                revisions: rows.iter().map(|row| row.revision).collect(),
                next: next_before,
            };
            let shown = Shown::History {
                rows: rows
                    .into_iter()
                    .map(|row| revision(row, writable, current))
                    .collect(),
                more: next_before.is_some(),
            };
            (shown, Some(next))
        }
        Host::Review {
            review,
            review_until,
            changes,
            learned_changes,
            name_becomes_visible,
            unmapped,
            unmapped_more,
        } => {
            let asked = asked.ok_or(Status::Unavailable)?;
            let shown = Shown::Review {
                changes: changes.into_iter().map(Into::into).collect(),
                learned: learned_changes.into_iter().map(Into::into).collect(),
                name_becomes_visible,
                unmapped: unmapped.into_iter().map(Into::into).collect(),
                unmapped_more,
            };
            (shown, Some(reviewed(asked, review, review_until)))
        }
        Host::Applied {
            revision,
            receipt,
            replayed,
        } => {
            // A restore keeps the learning rule, so it could not undo this one.
            let learning = matches!(asked, Some((_, AssistantPersonaChange::Learning { .. })));
            let shown = Shown::Applied {
                revision,
                receipt: receipt.to_string(),
                replayed,
            };
            // A replay can name a change that is no longer the newest one.
            let undoable = current == revision && !learning;
            (shown, undoable.then_some(Bound::Applied { revision }))
        }
        Host::Unchanged {} => (Shown::Unchanged, None),
        Host::Exported { toml, .. } => (
            Shown::Exported {
                document: toml.into_bytes(),
            },
            None,
        ),
        Host::Refused { reason, field } => (
            Shown::Refused {
                reason: reason.into(),
                field: field.map(Into::into),
            },
            None,
        ),
        Host::Learning {
            chosen,
            inherited,
            enabled,
            selectable,
        } => (
            Shown::Learning {
                chosen: chosen.map(Into::into),
                inherited: inherited.into(),
                enabled,
                selectable: selectable.into_iter().map(Into::into).collect(),
                writable: release_command.is_none(),
            },
            Some(Bound::Learning { expected: current }),
        ),
        Host::LearningReview {
            review,
            review_until,
            previous,
            next,
            inherits,
        } => {
            let asked = asked.ok_or(Status::Unavailable)?;
            let shown = Shown::LearningReview {
                previous: previous.into(),
                next: next.into(),
                inherits,
            };
            (shown, Some(reviewed(asked, review, review_until)))
        }
        Host::Conflict {} => (Shown::Changed, None),
        Host::Protected {} => (Shown::Protected, None),
    })
}

#[cfg(feature = "onion")]
impl MobilePersonaReview {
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
    async fn edit_persona(
        &self,
        command: MobilePersonaCommand,
        reviewed: Option<Arc<MobilePersonaReview>>,
    ) -> MobilePersonaPage {
        let started = Instant::now();
        let Some(review) = reviewed else {
            return match command {
                MobilePersonaCommand::Load => self
                    .load_persona(started)
                    .await
                    .unwrap_or_else(MobilePersonaPage::from),
                _ => MobilePersonaPage::missing(Status::RefreshRequired),
            };
        };
        if !review.reader.ptr_eq(&Arc::downgrade(&self.reader)) {
            return MobilePersonaPage::missing(Status::RefreshRequired);
        }
        let Some(saved) = review.open() else {
            return MobilePersonaPage::missing(Status::RefreshRequired);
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
            Err(Status::RefreshRequired.into())
        };
        match (step, unsettled) {
            (Err(_), Some(open)) => self.persona_open(started, Status::Unconfirmed, open),
            (Err(stop), None) => stop.into(),
            (Ok(Step::Read(action)), _) => self
                .read_persona(started, grant, until, action)
                .await
                .unwrap_or_else(MobilePersonaPage::from),
            (Ok(Step::Write { attempt, sent }), _) => {
                self.apply_persona(started, grant, until, attempt, sent)
                    .await
            }
        }
    }

    fn persona_request(
        &self,
        grant_revision: NonZeroU64,
        action: AssistantPersonaEditorAction,
    ) -> AssistantPersonaEditorRequest {
        AssistantPersonaEditorRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            action,
        }
    }

    async fn load_persona(&self, started: Instant) -> Result<MobilePersonaPage, Stop> {
        if !self.reader.current() {
            return Err(Status::RefreshRequired.into());
        }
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
            return Err(Status::Denied.into());
        }
        let budget =
            valid_interval(permissions.checked_at, permissions.expires_at).min(LEASE_MILLIS);
        self.read_persona(
            started,
            permissions.grant_revision,
            started + Duration::from_millis(budget),
            AssistantPersonaEditorAction::Show {},
        )
        .await
    }

    /// One read or preview. It stores nothing and is never repeated here.
    async fn read_persona(
        &self,
        started: Instant,
        grant: NonZeroU64,
        until: Instant,
        action: AssistantPersonaEditorAction,
    ) -> Result<MobilePersonaPage, Stop> {
        let first = matches!(action, AssistantPersonaEditorAction::Show {});
        let previewed = match &action {
            AssistantPersonaEditorAction::Preview { expected, change } => {
                Some((*expected, change.clone()))
            }
            _ => None,
        };
        let request = self.persona_request(grant, action);
        if request.validate().is_err() {
            return Err(invalid(&request));
        }
        let reply = self
            .exchange_persona_editor(request, (false, Some(until)))
            .await
            .map_err(|status| refused_read(status, first))?;
        let page = self.persona_page(started, reply, previewed)?;
        if page.valid_for_millis == 0 {
            return Err(Status::RefreshRequired.into());
        }
        Ok(page)
    }

    /// Sends one confirmed change once, or asks again for its outcome.
    async fn apply_persona(
        &self,
        started: Instant,
        grant: NonZeroU64,
        until: Instant,
        attempt: Attempt,
        sent: bool,
    ) -> MobilePersonaPage {
        let open = |status, sent| {
            self.persona_open(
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
        let request = self.persona_request(grant, attempt.action());
        if request.validate().is_err() {
            return if sent {
                open(Status::Unconfirmed, true)
            } else {
                MobilePersonaPage::missing(Status::Denied)
            };
        }
        let asked = Some((attempt.expected, attempt.change.clone()));
        let operation = (true, (!sent).then_some(until));
        match self.exchange_persona_editor(request, operation).await {
            Ok(reply) if settles(&reply.result, sent) => self
                .persona_page(started, reply, asked)
                .unwrap_or_else(|_| open(Status::Unconfirmed, true)),
            Ok(_) => open(Status::Unconfirmed, true),
            Err(status) => match lost(status, sent) {
                Status::Unconfirmed => open(Status::Unconfirmed, true),
                // The connection failed, so nothing was sent.
                Status::Unavailable => open(Status::Unavailable, false),
                status => MobilePersonaPage::missing(status),
            },
        }
    }

    /// A page whose time is already over is valid for zero milliseconds and
    /// has no review.
    fn persona_page(
        &self,
        started: Instant,
        reply: AssistantPersonaEditorReply,
        asked: Option<(u64, AssistantPersonaChange)>,
    ) -> Result<MobilePersonaPage, Status> {
        let AssistantPersonaEditorReply {
            grant_revision,
            persona_revision,
            checked_at,
            expires_at,
            writable,
            result,
            ..
        } = reply;
        let expires = ends(&result, expires_at);
        let command = (!writable).then(|| self.persona_release_command());
        let (result, next) = project(result, persona_revision, command, asked)?;
        let valid = valid_interval(checked_at, expires).min(LEASE_MILLIS);
        let until = started + Duration::from_millis(valid);
        let live = Instant::now() < until && self.reader.current();
        Ok(MobilePersonaPage {
            status: Status::Ready,
            valid_for_millis: if live { valid } else { 0 },
            result: Some(result),
            review: next.filter(|_| live).map(|state| {
                self.persona_review(Authority {
                    grant: grant_revision,
                    until,
                    state,
                })
            }),
        })
    }

    /// Keeps a confirmed change without an answer for its retry.
    fn persona_open(&self, started: Instant, status: Status, open: Authority) -> MobilePersonaPage {
        let sent = matches!(open.state, Bound::Open { sent: true, .. });
        let valid = if sent {
            0
        } else {
            unsent_millis(open.until, started, Instant::now())
        };
        MobilePersonaPage {
            valid_for_millis: valid,
            review: (sent || valid > 0).then(|| self.persona_review(open)),
            ..MobilePersonaPage::missing(status)
        }
    }

    fn persona_review(&self, page: Authority) -> Arc<MobilePersonaReview> {
        Arc::new(MobilePersonaReview {
            reader: Arc::downgrade(&self.reader),
            page: Mutex::new(Some(page)),
        })
    }

    /// Runs on the host only. It is shown and never executed here.
    fn persona_release_command(&self) -> String {
        format!(
            "harw uia persona --device {} --instance {} remote-edit --access edit",
            self.reader.local.node_id().as_str(),
            self.reader.expected.key.instance_id.as_str()
        )
    }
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

/// Both directions of the values that the app can also choose.
#[cfg(feature = "onion")]
macro_rules! mirrored {
    ($host:ident, $app:ident, $($variant:ident),+) => {
        projection!($host, $app, $($variant),+);
        projection!($app, $host, $($variant),+);
    };
}

#[cfg(feature = "onion")]
mirrored!(
    AssistantPersonaField,
    MobilePersonaField,
    Name,
    SelfDescription,
    Gender,
    Pronouns,
    FormOfAddress,
    UserFormOfAddress,
    Language,
    Age,
    Traits,
    Humor,
    CommunicationStyle,
    WorkingStyle,
    Interests,
    RelationshipStyle,
    Initiative,
    Anniversary
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantPersonaInitiative,
    MobilePersonaInitiative,
    Reactive,
    Proactive
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantPersonaAnniversary,
    MobilePersonaAnniversary,
    Off,
    Notify
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantPersonaLearningMode,
    MobilePersonaLearningMode,
    Off,
    Proposals,
    Automatic
);
#[cfg(feature = "onion")]
projection!(
    AssistantPersonaOrigin,
    MobilePersonaOrigin,
    Unset,
    Inherited,
    Owner,
    Learned
);
#[cfg(feature = "onion")]
projection!(
    AssistantLearnedValue,
    MobilePersonaLearnedValue,
    Concise,
    Detailed,
    Conversational,
    Formal,
    Music,
    Science,
    Literature,
    Art,
    VerifiedCheckpoint,
    EvidenceFirst,
    AttemptAware
);
#[cfg(feature = "onion")]
projection!(
    AssistantLearnedField,
    MobilePersonaField,
    CommunicationStyle,
    Interests,
    SelfDescription,
    WorkingStyle
);
#[cfg(feature = "onion")]
projection!(
    AssistantPersonaSource,
    MobilePersonaSource,
    Installed,
    OwnerEdit,
    Learned,
    LearnedRemoved,
    Restore,
    Import,
    Unknown
);
#[cfg(feature = "onion")]
projection!(
    AssistantPersonaDocument,
    MobilePersonaDocument,
    Identity,
    Personality,
    User,
    Toml
);
#[cfg(feature = "onion")]
projection!(
    AssistantPersonaRefusal,
    MobilePersonaRefusal,
    InvalidValue,
    PrivateData,
    LooksLikeInstruction,
    AgeOutsideCalendar,
    UnsupportedImport,
    NotSupported,
    TooLarge
);

#[cfg(feature = "onion")]
impl From<AssistantPersonaLeapDay> for MobilePersonaLeapDay {
    fn from(item: AssistantPersonaLeapDay) -> Self {
        match item {
            AssistantPersonaLeapDay::February28 => Self::February,
            AssistantPersonaLeapDay::March1 => Self::March,
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobilePersonaLeapDay> for AssistantPersonaLeapDay {
    fn from(item: MobilePersonaLeapDay) -> Self {
        match item {
            MobilePersonaLeapDay::February => Self::February28,
            MobilePersonaLeapDay::March => Self::March1,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantPersonaAge> for MobilePersonaAge {
    fn from(item: AssistantPersonaAge) -> Self {
        match item {
            AssistantPersonaAge::Unspecified {} => Self::Unspecified,
            AssistantPersonaAge::Fixed { years } => Self::Fixed { years },
            AssistantPersonaAge::BirthDate {
                birth_date,
                time_zone,
                leap_day,
            } => Self::BirthDate {
                birth_date: birth_date.to_string(),
                time_zone,
                leap_day: leap_day.into(),
            },
            AssistantPersonaAge::Anchored {
                years,
                as_of_local_date,
                birthday,
                time_zone,
                leap_day,
            } => Self::Anchored {
                years,
                as_of: as_of_local_date.to_string(),
                birthday: birthday.map(|day| MobilePersonaMonthDay {
                    month: day.month,
                    day: day.day,
                }),
                time_zone,
                leap_day: leap_day.into(),
            },
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantPersonaValue> for MobilePersonaValue {
    fn from(item: AssistantPersonaValue) -> Self {
        match item {
            AssistantPersonaValue::Text { text } => Self::Text { text },
            AssistantPersonaValue::Labels { labels } => Self::Labels { labels },
            AssistantPersonaValue::Age { age } => Self::Age { age: age.into() },
            AssistantPersonaValue::Initiative { initiative } => Self::Initiative {
                initiative: initiative.into(),
            },
            AssistantPersonaValue::Anniversary { anniversary } => Self::Anniversary {
                anniversary: anniversary.into(),
            },
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantPersonaFieldRow> for MobilePersonaRow {
    fn from(item: AssistantPersonaFieldRow) -> Self {
        Self {
            field: item.field.into(),
            language: item.language,
            origin: item.origin.into(),
            value: item.value.map(Into::into),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantPersonaDifference> for MobilePersonaDifference {
    fn from(item: AssistantPersonaDifference) -> Self {
        Self {
            field: item.field.into(),
            language: item.language,
            previous: item.previous.map(Into::into),
            current: item.current.map(Into::into),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantPersonaLearnedDifference> for MobilePersonaLearnedDifference {
    fn from(item: AssistantPersonaLearnedDifference) -> Self {
        Self {
            field: item.slot.field.into(),
            scope: item.slot.scope.into(),
            previous: item.previous.map(Into::into),
            current: item.current.map(Into::into),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantPersonaLearning> for MobilePersonaLearningRule {
    fn from(item: AssistantPersonaLearning) -> Self {
        Self {
            mode: item.mode.into(),
            automatic_fields: item.automatic_fields.into_iter().map(Into::into).collect(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantPersonaUnmapped> for MobilePersonaUnmapped {
    fn from(item: AssistantPersonaUnmapped) -> Self {
        Self {
            document: item.document.into(),
            text: item.text,
        }
    }
}

#[cfg(feature = "onion")]
fn revision(
    item: AssistantPersonaHistoryRow,
    writable: bool,
    current: u64,
) -> MobilePersonaRevision {
    MobilePersonaRevision {
        restorable: writable && item.revision < current,
        revision: item.revision,
        source: item.source.into(),
        restored: item.restored_revision,
        recorded_at: item.recorded_at.map(|time| time.to_string()),
        receipt: item.receipt.map(|receipt| receipt.to_string()),
        changes: item.changes.into_iter().map(Into::into).collect(),
        learned: item.learned_changes.into_iter().map(Into::into).collect(),
        learned_forgotten: item.learned_value_forgotten,
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use AssistantPersonaEditorAction as Action;
    use MobilePersonaCommand as Command;
    use serde_json::{Value, json};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn text(field: MobilePersonaField, text: &str) -> MobilePersonaEdit {
        MobilePersonaEdit {
            field,
            value: Some(MobilePersonaValue::Text { text: text.into() }),
        }
    }

    fn born(birth_date: &str) -> MobilePersonaEdit {
        MobilePersonaEdit {
            field: MobilePersonaField::Age,
            value: Some(MobilePersonaValue::Age {
                age: MobilePersonaAge::BirthDate {
                    birth_date: birth_date.into(),
                    time_zone: "Europe/Berlin".into(),
                    leap_day: MobilePersonaLeapDay::March,
                },
            }),
        }
    }

    fn attempt() -> Attempt {
        Attempt {
            expected: 3,
            change: AssistantPersonaChange::Restore { revision: 1 },
            review: "cd".repeat(32),
            review_until: Timestamp::UNIX_EPOCH,
            request_id: "request-1".into(),
            share_name: false,
        }
    }

    fn history(next: Option<u64>) -> Bound {
        Bound::History {
            expected: 3,
            revisions: vec![3, 2, 1],
            next,
        }
    }

    fn request(action: Action) -> serde_json::Result<AssistantPersonaEditorRequest> {
        Ok(AssistantPersonaEditorRequest {
            instance: serde_json::from_value(json!({
                "key": {
                    "scope": {
                        "issuer": "host", "issuer_key_fingerprint": vec![1u8; 32],
                        "tenant": "tenant", "user_id": "owner",
                    },
                    "instance_id": "first",
                },
                "coordinator": {"node": "host", "key_fingerprint": vec![1u8; 32], "epoch": 1},
            }))?,
            definition: serde_json::from_value(json!({
                "id": "personal", "revision": 1, "digest": "ab".repeat(32),
            }))?,
            config_revision: NonZeroU64::MIN,
            grant_revision: NonZeroU64::MIN,
            action,
        })
    }

    fn result(value: Value) -> serde_json::Result<AssistantPersonaEditorResult> {
        serde_json::from_value(value)
    }

    fn refreshes(state: Bound, command: Command) -> bool {
        matches!(
            state.step(command),
            Err(Stop::Status(Status::RefreshRequired))
        )
    }

    #[test]
    fn each_page_permits_only_its_own_steps() {
        let view = || Bound::View { expected: 3 };
        assert!(matches!(
            view().step(Command::History),
            Ok(Step::Read(Action::History { before: None }))
        ));
        assert!(matches!(
            view().step(Command::Export),
            Ok(Step::Read(Action::Export {}))
        ));
        assert!(matches!(
            view().step(Command::Preview {
                edits: vec![text(MobilePersonaField::Name, "Mira")]
            }),
            Ok(Step::Read(Action::Preview { expected: 3, .. }))
        ));
        for command in [
            Command::Load,
            Command::Older,
            Command::Restore { index: 0 },
            Command::Undo,
            Command::Confirm { share_name: true },
            Command::Retry,
        ] {
            assert!(refreshes(view(), command));
        }

        assert!(matches!(
            history(Some(1)).step(Command::Older),
            Ok(Step::Read(Action::History { before: Some(1) }))
        ));
        assert!(refreshes(history(None), Command::Older));
        assert!(refreshes(history(Some(1)), Command::Export));

        for command in [Command::History, Command::Retry, Command::Undo] {
            assert!(refreshes(Bound::Reviewed(attempt()), command));
        }
        for command in [Command::Confirm { share_name: false }, Command::Load] {
            let open = Bound::Open {
                attempt: attempt(),
                sent: true,
            };
            assert!(refreshes(open, command));
        }
    }

    #[test]
    fn only_an_earlier_revision_of_the_page_can_be_restored() {
        assert!(matches!(
            history(None).step(Command::Restore { index: 1 }),
            Ok(Step::Read(Action::Preview {
                expected: 3,
                change: AssistantPersonaChange::Restore { revision: 2 },
            }))
        ));
        assert!(refreshes(history(None), Command::Restore { index: 0 }));
        assert!(refreshes(history(None), Command::Restore { index: 3 }));
    }

    #[test]
    fn a_retry_repeats_the_confirmed_request_exactly() -> TestResult {
        let Ok(Step::Write { attempt, sent }) =
            Bound::Reviewed(attempt()).step(Command::Confirm { share_name: true })
        else {
            return Err("no change".into());
        };
        assert!(!sent);
        let first = attempt.action();
        assert!(matches!(
            &first,
            Action::Apply { request_id, share_name: true, .. } if request_id == "request-1"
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
    fn a_change_is_taken_once_and_a_read_page_stays() {
        let review = |state| MobilePersonaReview {
            reader: Weak::new(),
            page: Mutex::new(Some(Authority {
                grant: NonZeroU64::MIN,
                until: Instant::now(),
                state,
            })),
        };
        let page = review(history(None));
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
        let protected = result(json!({"kind": "protected"}))?;
        assert!(settles(&protected, false) && !settles(&protected, true));
        assert!(settles(&result(json!({"kind": "conflict"}))?, true));
        Ok(())
    }

    #[test]
    fn an_unsent_change_counts_its_time_from_the_start_of_the_call() {
        let started = Instant::now();
        let until = started + Duration::from_secs(80);
        let failed = started + Duration::from_secs(40);
        assert_eq!(unsent_millis(until, started, failed), 80_000);
        assert_eq!(unsent_millis(until, started, until), 0);
    }

    #[test]
    fn only_the_first_read_can_tell_that_the_host_has_no_editor() {
        assert_eq!(refused_read(Status::Denied, true), Status::Unsupported);
        assert_eq!(refused_read(Status::Denied, false), Status::Denied);
        assert_eq!(refused_read(Status::Revoked, true), Status::Unavailable);
        assert_eq!(
            refused_read(Status::Revoked, false),
            Status::RefreshRequired
        );
        assert_eq!(refused_read(Status::Busy, true), Status::Busy);
    }

    #[test]
    fn languages_stay_apart_and_unknown_values_stay_unknown() -> TestResult {
        let view = result(json!({
            "kind": "view",
            "fields": [
                {"field": "pronouns", "origin": "inherited",
                 "value": {"kind": "labels", "labels": []}},
                {"field": "pronouns", "language": "de", "origin": "owner",
                 "value": {"kind": "labels", "labels": ["sie"]}},
                {"field": "humor", "origin": "unset"},
            ],
        }))?;
        let (shown, next) = project(view, 0, Some("command".into()), None).map_err(|_| "view")?;
        let MobilePersonaResult::View {
            revision: 0,
            fields,
            created_at: None,
            age_years: None,
            next_anniversary: None,
            release_command: Some(_),
        } = shown
        else {
            return Err("no view".into());
        };
        assert!(matches!(next, Some(Bound::View { expected: 0 })));
        assert_eq!(fields.len(), 3);
        assert_eq!(fields[0].language, None);
        assert_eq!(
            fields[0].value,
            Some(MobilePersonaValue::Labels { labels: Vec::new() })
        );
        assert_eq!(fields[1].language.as_deref(), Some("de"));
        assert_eq!(fields[1].origin, MobilePersonaOrigin::Owner);
        assert_eq!(fields[2].origin, MobilePersonaOrigin::Unset);
        assert_eq!(fields[2].value, None);
        Ok(())
    }

    #[test]
    fn a_history_offers_earlier_revisions_only_to_a_device_that_may_write() -> TestResult {
        let rows = json!({
            "kind": "history",
            "rows": [
                {"revision": 1, "source": "unknown", "changes": [], "learned_changes": [],
                 "learned_value_forgotten": true},
                {"revision": 0, "source": "installed", "changes": [], "learned_changes": [],
                 "learned_value_forgotten": false},
            ],
        });
        for writable in [true, false] {
            let command = (!writable).then(|| "command".to_owned());
            let (shown, next) =
                project(result(rows.clone())?, 1, command, None).map_err(|_| "history")?;
            let MobilePersonaResult::History { rows, more: false } = shown else {
                return Err("no history".into());
            };
            assert!(rows[0].recorded_at.is_none() && rows[0].learned_forgotten);
            assert!(rows[0].source == MobilePersonaSource::Unknown && !rows[0].restorable);
            assert_eq!(rows[1].restorable, writable);
            assert!(matches!(next, Some(Bound::History { next: None, .. })));
        }
        Ok(())
    }

    #[test]
    fn imported_text_is_normalized_and_other_bytes_are_refused() {
        assert!(matches!(
            import(
                MobilePersonaDocument::Toml,
                b"\xef\xbb\xbf[persona]\r\nname = \"Mira\"\r\n".to_vec()
            ),
            Ok(AssistantPersonaChange::ImportToml { text })
                if text == "[persona]\nname = \"Mira\"\n"
        ));
        assert!(matches!(
            import(MobilePersonaDocument::User, b"# User".to_vec()),
            Ok(AssistantPersonaChange::ImportMarkdown {
                identity: None,
                personality: None,
                user: Some(text),
            }) if text == "# User"
        ));
        assert!(matches!(
            import(MobilePersonaDocument::Identity, vec![0xff]),
            Err(Stop::Refused(MobilePersonaRefusal::UnsupportedImport, None))
        ));
        assert!(matches!(
            import(
                MobilePersonaDocument::Identity,
                vec![b'a'; ASSISTANT_PERSONA_DOCUMENT_BYTES + 1]
            ),
            Err(Stop::Refused(MobilePersonaRefusal::TooLarge, None))
        ));
    }

    #[test]
    fn an_edit_keeps_no_value_apart_from_an_empty_list() {
        for impossible in ["2025-02-29", "2000-1-1", "2000-01-01T00:00:00", ""] {
            assert!(matches!(
                edit(born(impossible)),
                Err(Stop::Refused(
                    MobilePersonaRefusal::InvalidValue,
                    Some(MobilePersonaField::Age)
                ))
            ));
        }
        assert!(matches!(
            edit(born("2000-02-29")),
            Ok(AssistantPersonaFieldEdit {
                field: AssistantPersonaField::Age,
                edit: AssistantPersonaEdit::Set {
                    value: AssistantPersonaValue::Age {
                        age: AssistantPersonaAge::BirthDate {
                            leap_day: AssistantPersonaLeapDay::March1,
                            ..
                        }
                    }
                },
            })
        ));
        let traits = |value| MobilePersonaEdit {
            field: MobilePersonaField::Traits,
            value,
        };
        assert!(matches!(
            edit(traits(None)).map(|row| row.edit),
            Ok(AssistantPersonaEdit::Inherit {})
        ));
        assert!(matches!(
            edit(traits(Some(MobilePersonaValue::Labels { labels: Vec::new() })))
                .map(|row| row.edit),
            Ok(AssistantPersonaEdit::Set {
                value: AssistantPersonaValue::Labels { labels }
            }) if labels.is_empty()
        ));
    }

    #[test]
    fn a_refused_edit_names_its_first_impossible_field() -> TestResult {
        let edits = vec![
            text(MobilePersonaField::Name, "Mira"),
            text(MobilePersonaField::Humor, "two\nlines"),
        ];
        let view = Bound::View { expected: 0 };
        let Ok(Step::Read(action)) = view.step(Command::Preview { edits }) else {
            return Err("no preview".into());
        };
        let request = request(action)?;
        assert!(request.validate().is_err());
        assert!(matches!(
            invalid(&request),
            Stop::Refused(
                MobilePersonaRefusal::InvalidValue,
                Some(MobilePersonaField::Humor)
            )
        ));
        Ok(())
    }

    #[test]
    fn only_the_newest_change_can_be_undone() -> TestResult {
        for (current, newest) in [(4, true), (5, false)] {
            let applied = result(json!({
                "kind": "applied", "revision": 4, "receipt": "ef".repeat(32), "replayed": true,
            }))?;
            let (shown, next) = project(applied, current, None, None).map_err(|_| "applied")?;
            assert!(matches!(
                shown,
                MobilePersonaResult::Applied {
                    revision: 4,
                    replayed: true,
                    ..
                }
            ));
            assert_eq!(next.is_some(), newest);
            if let Some(next) = next {
                assert!(matches!(
                    next.step(Command::Undo),
                    Ok(Step::Read(Action::Preview {
                        expected: 4,
                        change: AssistantPersonaChange::Restore { revision: 3 },
                    }))
                ));
            }
        }
        Ok(())
    }

    fn rule(mode: MobilePersonaLearningMode, fields: &[MobilePersonaField]) -> Command {
        Command::ChooseLearning {
            choice: Some(MobilePersonaLearningRule {
                mode,
                automatic_fields: fields.to_vec(),
            }),
        }
    }

    #[test]
    fn a_learning_rule_is_chosen_only_from_its_page() -> TestResult {
        use MobilePersonaLearningMode as Mode;
        let page = || Bound::Learning { expected: 3 };
        assert!(matches!(
            Bound::View { expected: 3 }.step(Command::Learning),
            Ok(Step::Read(Action::ShowLearning {}))
        ));
        let follow = || Command::ChooseLearning { choice: None };
        assert!(refreshes(Bound::View { expected: 3 }, follow()));
        assert!(refreshes(page(), Command::Learning));
        assert!(refreshes(page(), Command::Undo));
        for (command, wanted) in [
            (follow(), json!({"kind": "learning"})),
            (
                rule(Mode::Off, &[]),
                json!({"kind": "learning", "choice": {"mode": "off"}}),
            ),
            (
                rule(Mode::Proposals, &[]),
                json!({"kind": "learning", "choice": {"mode": "proposals"}}),
            ),
            (
                rule(
                    Mode::Automatic,
                    &[
                        MobilePersonaField::Interests,
                        MobilePersonaField::CommunicationStyle,
                    ],
                ),
                json!({"kind": "learning", "choice": {"mode": "automatic",
                       "automatic_fields": ["interests", "communication_style"]}}),
            ),
        ] {
            let Ok(Step::Read(action)) = page().step(command) else {
                return Err("no preview".into());
            };
            assert!(request(action.clone())?.validate().is_ok());
            let Action::Preview {
                expected: 3,
                change,
            } = action
            else {
                return Err("no change".into());
            };
            assert_eq!(serde_json::to_value(change)?, wanted);
        }

        // Nothing is sent for a rule that can never be accepted.
        let Ok(Step::Read(action)) = page().step(rule(Mode::Automatic, &[])) else {
            return Err("no preview".into());
        };
        let empty = request(action)?;
        assert!(empty.validate().is_err());
        assert!(matches!(
            invalid(&empty),
            Stop::Refused(MobilePersonaRefusal::InvalidValue, None)
        ));
        assert!(matches!(
            page().step(rule(Mode::Automatic, &[MobilePersonaField::Humor])),
            Err(Stop::Refused(
                MobilePersonaRefusal::InvalidValue,
                Some(MobilePersonaField::Humor)
            ))
        ));
        Ok(())
    }

    #[test]
    fn the_learning_page_keeps_a_missing_choice_apart_from_off() -> TestResult {
        let shown = json!({
            "kind": "learning", "inherited": {"mode": "off"}, "enabled": false,
            "selectable": ["interests"],
        });
        for writable in [true, false] {
            let command = (!writable).then(|| "command".to_owned());
            let (shown, next) =
                project(result(shown.clone())?, 3, command, None).map_err(|_| "learning")?;
            let MobilePersonaResult::Learning {
                chosen: None,
                inherited,
                enabled: false,
                selectable,
                writable: found,
            } = shown
            else {
                return Err("no rule".into());
            };
            assert_eq!(inherited.mode, MobilePersonaLearningMode::Off);
            assert_eq!(selectable, [MobilePersonaField::Interests]);
            assert_eq!(found, writable);
            assert!(matches!(next, Some(Bound::Learning { expected: 3 })));
        }
        Ok(())
    }

    fn learning_review() -> Value {
        json!({
            "kind": "learning_review", "review": "cd".repeat(32),
            "review_until": "2026-01-02T10:01:00Z", "previous": {"mode": "proposals"},
            "next": {"mode": "automatic", "automatic_fields": ["interests"]}, "inherits": true,
        })
    }

    #[test]
    fn a_learning_review_is_sent_as_it_is_and_offers_no_undo() -> TestResult {
        let asked = || Some((3, AssistantPersonaChange::Learning { choice: None }));
        assert!(project(result(learning_review())?, 3, None, None).is_err());
        let Ok((
            MobilePersonaResult::LearningReview {
                previous,
                next,
                inherits: true,
            },
            Some(page),
        )) = project(result(learning_review())?, 3, None, asked())
        else {
            return Err("no review".into());
        };
        assert_eq!(previous.mode, MobilePersonaLearningMode::Proposals);
        assert_eq!(next.automatic_fields, [MobilePersonaField::Interests]);
        let Ok(Step::Write { attempt, .. }) = page.step(Command::Confirm { share_name: false })
        else {
            return Err("no change".into());
        };
        let first = attempt.action();
        assert!(matches!(
            &first,
            Action::Apply {
                expected: 3,
                change: AssistantPersonaChange::Learning { choice: None },
                share_name: false,
                ..
            }
        ));
        let open = Bound::Open {
            attempt,
            sent: true,
        };
        let Ok(Step::Write { attempt, .. }) = open.step(Command::Retry) else {
            return Err("no retry".into());
        };
        assert!(attempt.action() == first);

        // A restore keeps the learning rule, so it cannot take this back.
        for (asked, undoable) in [
            (asked(), false),
            (
                Some((3, AssistantPersonaChange::Restore { revision: 1 })),
                true,
            ),
        ] {
            let applied = result(json!({
                "kind": "applied", "revision": 4, "receipt": "ef".repeat(32), "replayed": false,
            }))?;
            let (_, next) = project(applied, 4, None, asked).map_err(|_| "applied")?;
            assert_eq!(next.is_some(), undoable);
        }
        Ok(())
    }

    #[test]
    fn a_page_never_lasts_longer_than_its_review() -> TestResult {
        let expires: Timestamp = "2026-01-02T10:01:30Z".parse()?;
        let until: Timestamp = "2026-01-02T10:01:00Z".parse()?;
        let review = json!({
            "kind": "review", "review": "cd".repeat(32), "review_until": "2026-01-02T10:01:00Z",
            "changes": [], "learned_changes": [], "name_becomes_visible": false, "unmapped": [],
            "unmapped_more": false,
        });
        for value in [review, learning_review()] {
            assert_eq!(ends(&result(value)?, expires), until);
        }
        let other = result(json!({"kind": "unchanged"}))?;
        assert_eq!(ends(&other, expires), expires);
        Ok(())
    }
}

#[cfg(all(test, not(feature = "onion")))]
#[tokio::test]
async fn the_editor_needs_a_verified_visit() {
    let visit = MobilePersonalUiaVisit {};
    let page = visit.persona_editor(MobilePersonaCommand::Load, None).await;
    assert_eq!(page.status, Status::Unsupported);
    assert!(page.result.is_none() && page.review.is_none());
}
