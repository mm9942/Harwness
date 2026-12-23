//! Owner editing of one descriptive persona: show, history, reviewed change,
//! restore, export and import. No path, key, prompt, memory, learned evidence,
//! tool right or other authority can cross this boundary. A row or flag only
//! describes the stored persona. Every change needs its own exact review.

use std::num::NonZeroU64;

use harw_types::ContentDigest;
use jiff::{SignedDuration, Timestamp, civil::Date};
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, DefinitionRef, UiaProtocolError, is_safe_display_name,
    learning_control::{
        ASSISTANT_LEARNING_MAX_SLOTS, AssistantLearnedField, AssistantLearnedValue,
        AssistantLearningSlot,
    },
    safe_text,
    submit_wire::valid_request_id,
    workbench::text_valid,
};

/// Longest validity of a reply or review of all editor-style review kinds.
pub const ASSISTANT_REVIEW_SECS: i64 = 90;
pub const ASSISTANT_PERSONA_HISTORY_PAGE: usize = 10;
/// All documents of one import, or one export, together.
pub const ASSISTANT_PERSONA_DOCUMENT_BYTES: usize = 28 * 1024;
pub const ASSISTANT_PERSONA_UNMAPPED_BYTES: usize = 512;
const MAX_FIELDS: usize = 16;
const MAX_UNMAPPED: usize = 16;
// These bounds mirror the persona definition language.
const MAX_LABELS: usize = 16;
const MAX_LABEL_CHARS: usize = 96;
const MAX_DESCRIPTION_CHARS: usize = 1024;
const MAX_AGE_YEARS: u16 = 9_999;
const MAX_ZONE_BYTES: usize = 96;
const MAX_LANGUAGE_BYTES: usize = 35;
const MAX_LANGUAGES: usize = 16;
/// Pronouns and the two forms of address can have a value per reply language.
const LANGUAGE_FIELDS: usize = 3;
const MAX_VIEW_ROWS: usize = MAX_FIELDS + LANGUAGE_FIELDS * MAX_LANGUAGES;
/// Both sides of a change can name different languages.
const MAX_DIFFERENCES: usize = MAX_FIELDS + 2 * LANGUAGE_FIELDS * MAX_LANGUAGES;

/// A review token: 64 lowercase hexadecimal digits.
pub(super) fn token(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

pub(super) fn fresh(checked: Timestamp, until: Timestamp) -> bool {
    until > checked
        && until.duration_since(checked) <= SignedDuration::from_secs(ASSISTANT_REVIEW_SECS)
}

/// Syntax of an IANA time zone name. The host looks it up in its database.
pub(super) fn zone(name: &str) -> bool {
    name.len() <= MAX_ZONE_BYTES
        && name.split('/').all(|part| {
            part.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+'))
        })
}

/// A page may be short, because the shared carrier limit can end it early.
pub(super) fn page(offset: u16, rows: usize, next: Option<u16>, size: usize, max: u16) -> bool {
    let end = usize::from(offset) + rows;
    rows <= size
        && end <= usize::from(max)
        && next.is_none_or(|next| rows > 0 && usize::from(next) == end && next < max)
}

pub(super) fn labels(values: &[String]) -> bool {
    values.len() <= MAX_LABELS
        && values
            .iter()
            .enumerate()
            .all(|(i, value)| safe_text(value, MAX_LABEL_CHARS) && !values[..i].contains(value))
}

fn document(text: &str) -> bool {
    !text.trim().is_empty() && text_valid(text, ASSISTANT_PERSONA_DOCUMENT_BYTES, true)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPersonaField {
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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPersonaInitiative {
    Reactive,
    Proactive,
}

/// Day on which a 29 February birthday counts in a common year.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPersonaLeapDay {
    #[default]
    #[serde(rename = "february_28")]
    February28,
    #[serde(rename = "march_1")]
    March1,
}

/// Only a wish. Each notification still needs its own reviewed schedule.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPersonaAnniversary {
    Off,
    Notify,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPersonaMonthDay {
    pub month: u8,
    pub day: u8,
}

impl AssistantPersonaMonthDay {
    /// Checked in a leap year, so 29 February is a possible birthday.
    fn valid(&self) -> bool {
        match (i8::try_from(self.month), i8::try_from(self.day)) {
            (Ok(month), Ok(day)) => Date::new(2000, month, day).is_ok(),
            _ => false,
        }
    }
}

/// Fictional age of the persona, never the creation time of the instance.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantPersonaAge {
    /// Explicitly without an age. This also overrides an inherited age.
    Unspecified {},
    Fixed {
        years: u16,
    },
    BirthDate {
        birth_date: Date,
        time_zone: String,
        #[serde(default)]
        leap_day: AssistantPersonaLeapDay,
    },
    Anchored {
        years: u16,
        as_of_local_date: Date,
        /// None means the anniversary of the anchor date.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        birthday: Option<AssistantPersonaMonthDay>,
        time_zone: String,
        #[serde(default)]
        leap_day: AssistantPersonaLeapDay,
    },
}

impl AssistantPersonaAge {
    fn valid(&self) -> bool {
        match self {
            Self::Unspecified {} => true,
            Self::Fixed { years } => *years <= MAX_AGE_YEARS,
            Self::BirthDate {
                birth_date,
                time_zone,
                ..
            } => birth_date.year() >= 1 && zone(time_zone),
            Self::Anchored {
                years,
                as_of_local_date,
                birthday,
                time_zone,
                ..
            } => {
                *years <= MAX_AGE_YEARS
                    && as_of_local_date.year() >= 1
                    && birthday
                        .as_ref()
                        .is_none_or(AssistantPersonaMonthDay::valid)
                    && zone(time_zone)
            }
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantPersonaValue {
    Text {
        text: String,
    },
    /// An empty list is a value of its own and suppresses the inherited list.
    Labels {
        labels: Vec<String>,
    },
    Age {
        age: AssistantPersonaAge,
    },
    Initiative {
        initiative: AssistantPersonaInitiative,
    },
    Anniversary {
        anniversary: AssistantPersonaAnniversary,
    },
}

impl AssistantPersonaValue {
    fn fits(&self, field: AssistantPersonaField) -> bool {
        use AssistantPersonaField as F;
        match (field, self) {
            (F::Name, Self::Text { text }) => is_safe_display_name(text),
            (F::SelfDescription, Self::Text { text }) => safe_text(text, MAX_DESCRIPTION_CHARS),
            (
                F::Gender
                | F::FormOfAddress
                | F::UserFormOfAddress
                | F::Language
                | F::Humor
                | F::CommunicationStyle
                | F::WorkingStyle
                | F::RelationshipStyle,
                Self::Text { text },
            ) => safe_text(text, MAX_LABEL_CHARS),
            (F::Pronouns | F::Traits | F::Interests, Self::Labels { labels: values }) => {
                labels(values)
            }
            (F::Age, Self::Age { age }) => age.valid(),
            (F::Initiative, Self::Initiative { .. })
            | (F::Anniversary, Self::Anniversary { .. }) => true,
            _ => false,
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantPersonaEdit {
    /// Drop the owner value and use the installed definition again.
    Inherit {},
    Set {
        value: AssistantPersonaValue,
    },
}

/// A field without an edit keeps its current value.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPersonaFieldEdit {
    pub field: AssistantPersonaField,
    pub edit: AssistantPersonaEdit,
}

pub(super) fn edits_valid(edits: &[AssistantPersonaFieldEdit]) -> bool {
    (1..=MAX_FIELDS).contains(&edits.len())
        && edits.iter().enumerate().all(|(i, row)| {
            !edits[..i].iter().any(|other| other.field == row.field)
                && match &row.edit {
                    AssistantPersonaEdit::Inherit {} => true,
                    AssistantPersonaEdit::Set { value } => value.fits(row.field),
                }
        })
}

/// How far this assistant may adapt itself.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPersonaLearningMode {
    Off,
    /// Every change waits for the owner.
    Proposals,
    /// The listed fields may also learn without a review. Each one still
    /// needs its own permission.
    Automatic,
}

/// The learning rule of the persona. It is no persona text and reaches no
/// model.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPersonaLearning {
    pub mode: AssistantPersonaLearningMode,
    /// Only with `Automatic`, and then never empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub automatic_fields: Vec<AssistantLearnedField>,
}

impl AssistantPersonaLearning {
    fn valid(&self) -> bool {
        (self.mode == AssistantPersonaLearningMode::Automatic) == !self.automatic_fields.is_empty()
            && learning_fields_valid(&self.automatic_fields)
    }
}

/// Only these two fields can ever learn without a review.
fn learning_fields_valid(fields: &[AssistantLearnedField]) -> bool {
    fields.iter().enumerate().all(|(i, field)| {
        matches!(
            field,
            AssistantLearnedField::CommunicationStyle | AssistantLearnedField::Interests
        ) && !fields[..i].contains(field)
    })
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantPersonaChange {
    Edit {
        fields: Vec<AssistantPersonaFieldEdit>,
    },
    /// Write an earlier revision again as a new one.
    Restore { revision: u64 },
    /// Persona sections only. The sender turns CRLF into LF in all documents.
    ImportToml { text: String },
    /// Known headings of the three documents. The review shows other text.
    ImportMarkdown {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        identity: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        personality: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
    },
    /// Choose the learning rule. None returns to the installed definition.
    /// An older host refuses it as an invalid request.
    Learning {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        choice: Option<AssistantPersonaLearning>,
    },
}

impl AssistantPersonaChange {
    fn valid(&self, expected: u64) -> bool {
        match self {
            Self::Edit { fields } => edits_valid(fields),
            Self::Restore { revision } => *revision < expected,
            Self::ImportToml { text } => document(text),
            Self::ImportMarkdown {
                identity,
                personality,
                user,
            } => {
                let documents: Vec<&String> = [identity, personality, user]
                    .into_iter()
                    .flatten()
                    .collect();
                !documents.is_empty()
                    && documents.iter().all(|text| document(text))
                    && documents.iter().map(|text| text.len()).sum::<usize>()
                        <= ASSISTANT_PERSONA_DOCUMENT_BYTES
            }
            Self::Learning { choice } => {
                choice.as_ref().is_none_or(AssistantPersonaLearning::valid)
            }
        }
    }

    fn imports(&self) -> bool {
        matches!(self, Self::ImportToml { .. } | Self::ImportMarkdown { .. })
    }

    fn restores(&self) -> bool {
        matches!(self, Self::Restore { .. })
    }

    /// It has its own review, so that no older client can meet it.
    fn learns(&self) -> bool {
        matches!(self, Self::Learning { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantPersonaEditorAction {
    Show {},
    /// Newest first and strictly older than `before`. None starts at the
    /// current revision.
    History {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<u64>,
    },
    Preview {
        expected: u64,
        change: AssistantPersonaChange,
    },
    Apply {
        expected: u64,
        change: AssistantPersonaChange,
        review: String,
        review_until: Timestamp,
        request_id: String,
        /// Must be true when the review says that the new name becomes
        /// visible to others. The host checks it.
        #[serde(default)]
        share_name: bool,
    },
    Export {},
    /// The learning rule and what can be chosen. An older host refuses it as
    /// an invalid request.
    ShowLearning {},
}

impl AssistantPersonaEditorAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPersonaEditorRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub action: AssistantPersonaEditorAction,
}

impl AssistantPersonaEditorRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantPersonaEditorAction as A;
        self.instance.validate()?;
        self.definition.validate()?;
        let valid = match &self.action {
            A::Show {} | A::Export {} | A::ShowLearning {} => true,
            A::History { before } => *before != Some(0),
            A::Preview { expected, change } => *expected < u64::MAX && change.valid(*expected),
            A::Apply {
                expected,
                change,
                review,
                request_id,
                ..
            } => {
                *expected < u64::MAX
                    && change.valid(*expected)
                    && token(review)
                    && valid_request_id(request_id)
            }
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

/// Syntax of one concrete language tag such as `de` or `pt-BR`.
fn language_tag(tag: &str) -> bool {
    let mut parts = tag.split('-');
    tag.len() <= MAX_LANGUAGE_BYTES
        && parts.next().is_some_and(|primary| {
            matches!(primary.len(), 2..=3) && primary.bytes().all(|b| b.is_ascii_alphabetic())
        })
        && parts.all(|part| {
            matches!(part.len(), 1..=8) && part.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

/// Only pronouns and forms of address can belong to one reply language.
fn language_fits(field: AssistantPersonaField, language: Option<&str>) -> bool {
    language.is_none_or(|tag| {
        matches!(
            field,
            AssistantPersonaField::Pronouns
                | AssistantPersonaField::FormOfAddress
                | AssistantPersonaField::UserFormOfAddress
        ) && language_tag(tag)
    })
}

/// The general row and each language are separate. Tags ignore ASCII case.
fn same_language(one: Option<&str>, other: Option<&str>) -> bool {
    match (one, other) {
        (None, None) => true,
        (Some(one), Some(other)) => one.eq_ignore_ascii_case(other),
        _ => false,
    }
}

/// Where the effective value of a field comes from.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPersonaOrigin {
    Unset,
    Inherited,
    Owner,
    Learned,
}

/// One effective field. A missing row means that this host cannot edit the
/// field, which is different from an unset field.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPersonaFieldRow {
    pub field: AssistantPersonaField,
    /// Reply language of an owner value for pronouns or a form of address.
    /// None is the general value. A client that ignores this member must not
    /// merge the row with the general one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub origin: AssistantPersonaOrigin,
    /// None exactly for an unset field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<AssistantPersonaValue>,
}

impl AssistantPersonaFieldRow {
    fn valid(&self) -> bool {
        self.value.is_none() == (self.origin == AssistantPersonaOrigin::Unset)
            && language_fits(self.field, self.language.as_deref())
            && self
                .value
                .as_ref()
                .is_none_or(|value| value.fits(self.field))
    }
}

/// None means that the owner set no value on that side.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPersonaDifference {
    pub field: AssistantPersonaField,
    /// Reply language of the changed value. None is the general value. A client
    /// that ignores this member must not merge the row with the general one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<AssistantPersonaValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<AssistantPersonaValue>,
}

pub(super) fn differences_valid(rows: &[AssistantPersonaDifference]) -> bool {
    rows.len() <= MAX_DIFFERENCES
        && rows.iter().enumerate().all(|(i, row)| {
            row.previous != row.current
                && language_fits(row.field, row.language.as_deref())
                && [&row.previous, &row.current]
                    .into_iter()
                    .flatten()
                    .all(|value| value.fits(row.field))
                && !rows[..i].iter().any(|other| {
                    other.field == row.field
                        && same_language(other.language.as_deref(), row.language.as_deref())
                })
        })
}

/// None means that no learned value was active in this slot on that side.
/// The value itself differs. New evidence for the same value is no difference.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPersonaLearnedDifference {
    pub slot: AssistantLearningSlot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<AssistantLearnedValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<AssistantLearnedValue>,
}

fn learned_valid(rows: &[AssistantPersonaLearnedDifference]) -> bool {
    rows.len() <= ASSISTANT_LEARNING_MAX_SLOTS
        && rows.iter().enumerate().all(|(i, row)| {
            row.slot.valid()
                && row.previous != row.current
                && [row.previous, row.current]
                    .into_iter()
                    .flatten()
                    .all(|value| value.field() == row.slot.field)
                && !rows[..i].iter().any(|other| other.slot == row.slot)
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPersonaSource {
    Installed,
    OwnerEdit,
    Learned,
    LearnedRemoved,
    Restore,
    Import,
    /// An older entry does not record its source.
    Unknown,
}

/// One stored revision. It carries no authority to restore it. A forgotten
/// learned value is never contained in a difference.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPersonaHistoryRow {
    pub revision: u64,
    pub source: AssistantPersonaSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_revision: Option<u64>,
    /// None means that the journal holds no time for this revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<ContentDigest>,
    pub changes: Vec<AssistantPersonaDifference>,
    pub learned_changes: Vec<AssistantPersonaLearnedDifference>,
    pub learned_value_forgotten: bool,
}

impl AssistantPersonaHistoryRow {
    fn valid(&self, checked_at: Timestamp) -> bool {
        let installed = self.source == AssistantPersonaSource::Installed;
        installed == (self.revision == 0)
            && (!installed
                || (self.receipt.is_none()
                    && self.changes.is_empty()
                    && self.learned_changes.is_empty()
                    && !self.learned_value_forgotten))
            && self.restored_revision.is_some() == (self.source == AssistantPersonaSource::Restore)
            && self
                .restored_revision
                .is_none_or(|restored| restored < self.revision)
            && self.recorded_at.is_none_or(|time| time <= checked_at)
            && differences_valid(&self.changes)
            && learned_valid(&self.learned_changes)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPersonaDocument {
    Identity,
    Personality,
    User,
    Toml,
}

/// Imported text without a matching field. It is shown and never stored.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPersonaUnmapped {
    pub document: AssistantPersonaDocument,
    pub text: String,
}

impl AssistantPersonaUnmapped {
    fn valid(&self) -> bool {
        !self.text.trim().is_empty()
            && text_valid(&self.text, ASSISTANT_PERSONA_UNMAPPED_BYTES, true)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPersonaRefusal {
    InvalidValue,
    PrivateData,
    LooksLikeInstruction,
    AgeOutsideCalendar,
    UnsupportedImport,
    NotSupported,
    TooLarge,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantPersonaEditorResult {
    View {
        fields: Vec<AssistantPersonaFieldRow>,
        /// Creation of the instance, separate from the age of the persona.
        /// None means unknown.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        created_at: Option<Timestamp>,
        /// None means no age or no age on the current local date.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        age_years: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_anniversary: Option<Date>,
    },
    History {
        rows: Vec<AssistantPersonaHistoryRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_before: Option<u64>,
    },
    Review {
        review: String,
        review_until: Timestamp,
        changes: Vec<AssistantPersonaDifference>,
        learned_changes: Vec<AssistantPersonaLearnedDifference>,
        name_becomes_visible: bool,
        unmapped: Vec<AssistantPersonaUnmapped>,
        unmapped_more: bool,
    },
    Applied {
        revision: u64,
        receipt: ContentDigest,
        /// The host found the stored outcome of this request ID and did not
        /// act again.
        replayed: bool,
    },
    Unchanged {},
    Exported {
        toml: String,
        digest: ContentDigest,
    },
    Refused {
        reason: AssistantPersonaRefusal,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field: Option<AssistantPersonaField>,
    },
    Conflict {},
    /// This device may read but not write here.
    Protected {},
    Learning {
        /// The choice of the owner. None follows the installed definition.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        chosen: Option<AssistantPersonaLearning>,
        /// The rule of the installed definition.
        inherited: AssistantPersonaLearning,
        /// False means that the definition forbids learning. No choice
        /// changes that.
        enabled: bool,
        /// Fields that an automatic choice can list.
        selectable: Vec<AssistantLearnedField>,
    },
    /// The effect of a learning choice. Every automatic permission that was
    /// given before ends with it.
    LearningReview {
        review: String,
        review_until: Timestamp,
        previous: AssistantPersonaLearning,
        next: AssistantPersonaLearning,
        /// The definition decides again.
        inherits: bool,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPersonaEditorReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Zero identifies the installed definition without any change.
    pub persona_revision: u64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantPersonaEditorResult,
}

impl AssistantPersonaEditorReply {
    pub fn validate_for(
        &self,
        request: &AssistantPersonaEditorRequest,
    ) -> Result<(), UiaProtocolError> {
        use AssistantPersonaEditorAction as A;
        use AssistantPersonaEditorResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || !fresh(self.checked_at, self.expires_at)
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (
                A::Show {},
                R::View {
                    fields,
                    created_at,
                    age_years,
                    ..
                },
            ) => {
                fields.len() <= MAX_VIEW_ROWS
                    && fields.iter().enumerate().all(|(i, row)| {
                        row.valid()
                            && !fields[..i].iter().any(|other| {
                                other.field == row.field
                                    && same_language(
                                        other.language.as_deref(),
                                        row.language.as_deref(),
                                    )
                            })
                    })
                    && created_at.is_none_or(|time| time <= self.checked_at)
                    && age_years.is_none_or(|years| years <= MAX_AGE_YEARS)
            }
            (A::History { before }, R::History { rows, next_before }) => {
                self.history_valid(*before, rows, *next_before)
            }
            (
                A::Preview { expected, change },
                R::Review {
                    review,
                    review_until,
                    changes,
                    learned_changes,
                    name_becomes_visible,
                    unmapped,
                    unmapped_more,
                },
            ) if !change.learns() => {
                self.writable
                    && self.persona_revision == *expected
                    && token(review)
                    && fresh(self.checked_at, *review_until)
                    && *review_until <= self.expires_at
                    && differences_valid(changes)
                    && learned_valid(learned_changes)
                    && (change.restores() || !changes.is_empty() || !learned_changes.is_empty())
                    && (!*name_becomes_visible
                        || changes
                            .iter()
                            .any(|row| row.field == AssistantPersonaField::Name))
                    && (change.imports() || (unmapped.is_empty() && !*unmapped_more))
                    && unmapped.len() <= MAX_UNMAPPED
                    && unmapped.iter().all(AssistantPersonaUnmapped::valid)
            }
            (
                A::ShowLearning {},
                R::Learning {
                    chosen,
                    inherited,
                    selectable,
                    ..
                },
            ) => {
                chosen.as_ref().is_none_or(AssistantPersonaLearning::valid)
                    && inherited.valid()
                    && learning_fields_valid(selectable)
            }
            (
                A::Preview {
                    expected,
                    change: AssistantPersonaChange::Learning { choice },
                },
                R::LearningReview {
                    review,
                    review_until,
                    previous,
                    next,
                    inherits,
                },
            ) => {
                self.writable
                    && self.persona_revision == *expected
                    && token(review)
                    && fresh(self.checked_at, *review_until)
                    && *review_until <= self.expires_at
                    && previous.valid()
                    && next.valid()
                    && *inherits == choice.is_none()
                    && choice.as_ref().is_none_or(|choice| choice == next)
            }
            (
                A::Apply {
                    expected,
                    review_until,
                    ..
                },
                R::Applied {
                    revision, replayed, ..
                },
            ) => {
                self.writable
                    && *revision == expected + 1
                    && self.persona_revision >= *revision
                    && (*replayed
                        || (self.persona_revision == *revision
                            && fresh(self.checked_at, *review_until)))
            }
            (
                A::Preview { expected, change }
                | A::Apply {
                    expected, change, ..
                },
                R::Unchanged {},
            ) => !change.restores() && *expected == self.persona_revision,
            (A::Export {}, R::Exported { toml, digest }) => {
                document(toml) && *digest == ContentDigest::of(toml.as_bytes())
            }
            (A::Preview { .. } | A::Apply { .. } | A::Export {}, R::Refused { .. }) => true,
            (A::Preview { expected, .. } | A::Apply { expected, .. }, R::Conflict {}) => {
                *expected != self.persona_revision
            }
            (A::Preview { .. } | A::Apply { .. }, R::Protected {}) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }

    /// A page without gaps, so a missing revision cannot go unnoticed.
    fn history_valid(
        &self,
        before: Option<u64>,
        rows: &[AssistantPersonaHistoryRow],
        next_before: Option<u64>,
    ) -> bool {
        let first = before.map_or(self.persona_revision, |before| {
            self.persona_revision.min(before.saturating_sub(1))
        });
        rows.len() <= ASSISTANT_PERSONA_HISTORY_PAGE
            && rows.first().is_some_and(|row| row.revision == first)
            && rows
                .windows(2)
                .all(|pair| pair[1].revision.checked_add(1) == Some(pair[0].revision))
            && rows.iter().all(|row| row.valid(self.checked_at))
            && next_before
                == rows
                    .last()
                    .map(|row| row.revision)
                    .filter(|revision| *revision > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use serde_json::{Value, json};

    fn request(action: Value) -> Value {
        json!({
            "instance": {
                "key": {
                    "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                              "tenant":"tenant","user_id":"member"},
                    "instance_id":"assistant-1"
                },
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"personal","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "action":action
        })
    }

    fn reply(revision: u64, result: Value) -> Value {
        let mut reply = request(Value::Null);
        if let Some(fields) = reply.as_object_mut() {
            fields.remove("action");
        }
        reply["persona_revision"] = json!(revision);
        reply["checked_at"] = json!("2026-01-02T10:00:00Z");
        reply["expires_at"] = json!("2026-01-02T10:01:30Z");
        reply["writable"] = json!(true);
        reply["result"] = result;
        reply
    }

    fn valid(request: Value) -> TestResult<bool> {
        let request: AssistantPersonaEditorRequest =
            serde_json::from_value(request).map_err(ctx("request"))?;
        Ok(request.validate().is_ok())
    }

    fn accepts(request: Value, reply: Value) -> TestResult<bool> {
        let request: AssistantPersonaEditorRequest =
            serde_json::from_value(request).map_err(ctx("request"))?;
        let reply: AssistantPersonaEditorReply =
            serde_json::from_value(reply).map_err(ctx("reply"))?;
        Ok(reply.validate_for(&request).is_ok())
    }

    fn set_name(name: &str) -> Value {
        json!({"kind":"edit","fields":[
            {"field":"name","edit":{"kind":"set","value":{"kind":"text","text":name}}}
        ]})
    }

    fn preview(expected: u64, change: Value) -> Value {
        request(json!({"kind":"preview","expected":expected,"change":change}))
    }

    fn apply(expected: u64) -> Value {
        request(json!({
            "kind":"apply","expected":expected,"change":set_name("Mira"),
            "review":"cd".repeat(32),"review_until":"2026-01-02T10:01:00Z",
            "request_id":"request-1","share_name":true
        }))
    }

    fn review() -> Value {
        json!({
            "kind":"review","review":"cd".repeat(32),"review_until":"2026-01-02T10:01:00Z",
            "changes":[{"field":"name","current":{"kind":"text","text":"Mira"}}],
            "learned_changes":[],"name_becomes_visible":true,"unmapped":[],"unmapped_more":false
        })
    }

    fn applied(revision: u64, replayed: bool) -> Value {
        json!({"kind":"applied","revision":revision,"receipt":"ef".repeat(32),
               "replayed":replayed})
    }

    fn revision(number: u64) -> Value {
        if number == 0 {
            json!({"revision":0,"source":"installed","changes":[],"learned_changes":[],
                   "learned_value_forgotten":false})
        } else {
            json!({"revision":number,"source":"owner_edit","receipt":"ef".repeat(32),
                   "recorded_at":"2026-01-01T10:00:00Z",
                   "changes":[{"field":"humor","current":{"kind":"text","text":"dry"}}],
                   "learned_changes":[],"learned_value_forgotten":false})
        }
    }

    fn history(numbers: &[u64], next_before: Option<u64>) -> Value {
        let rows: Vec<Value> = numbers.iter().map(|number| revision(*number)).collect();
        let mut history = json!({"kind":"history","rows":rows});
        if let Some(next) = next_before {
            history["next_before"] = json!(next);
        }
        history
    }

    #[test]
    fn messages_round_trip_with_their_exact_bytes() -> TestResult {
        let view = json!({
            "kind":"view","created_at":"2026-01-01T10:00:00Z","age_years":30,
            "next_anniversary":"2026-05-04",
            "fields":[
                {"field":"name","origin":"owner","value":{"kind":"text","text":"Mira"}},
                {"field":"traits","origin":"owner","value":{"kind":"labels","labels":[]}},
                {"field":"humor","origin":"unset"},
                {"field":"initiative","origin":"inherited",
                 "value":{"kind":"initiative","initiative":"reactive"}},
                {"field":"anniversary","origin":"owner",
                 "value":{"kind":"anniversary","anniversary":"notify"}},
                {"field":"age","origin":"owner","value":{"kind":"age","age":{
                    "mode":"anchored","years":30,"as_of_local_date":"2025-05-04",
                    "birthday":{"month":2,"day":29},"time_zone":"Europe/Berlin",
                    "leap_day":"march_1"}}}
            ]
        });
        for (sent, answer) in [
            (request(json!({"kind":"show"})), reply(3, view)),
            (
                request(json!({"kind":"history"})),
                reply(1, history(&[1, 0], None)),
            ),
            (preview(3, set_name("Mira")), reply(3, review())),
            (apply(3), reply(4, applied(4, false))),
            (
                request(json!({"kind":"export"})),
                reply(
                    3,
                    json!({"kind":"exported","toml":"[persona]\n",
                           "digest":ContentDigest::of(b"[persona]\n")}),
                ),
            ),
            (
                preview(3, set_name("Mira")),
                reply(
                    3,
                    json!({"kind":"refused","reason":"private_data","field":"name"}),
                ),
            ),
        ] {
            let typed: AssistantPersonaEditorRequest =
                serde_json::from_value(sent.clone()).map_err(ctx("request"))?;
            assert_eq!(
                serde_json::to_value(&typed).map_err(ctx("encode request"))?,
                sent
            );
            let bound: AssistantPersonaEditorReply =
                serde_json::from_value(answer.clone()).map_err(ctx("reply"))?;
            bound.validate_for(&typed).map_err(ctx("valid reply"))?;
            assert_eq!(
                serde_json::to_value(&bound).map_err(ctx("encode reply"))?,
                answer
            );
        }
        Ok(())
    }

    fn learning(choice: Value) -> Value {
        json!({"kind":"learning","choice":choice})
    }

    fn automatic() -> Value {
        json!({"mode":"automatic","automatic_fields":["interests"]})
    }

    fn learning_review(next: Value, inherits: bool) -> Value {
        json!({"kind":"learning_review","review":"cd".repeat(32),
               "review_until":"2026-01-02T10:01:00Z","previous":{"mode":"proposals"},
               "next":next,"inherits":inherits})
    }

    #[test]
    fn a_learning_choice_round_trips_with_its_exact_bytes() -> TestResult {
        let shown = json!({"kind":"learning","chosen":automatic(),
                           "inherited":{"mode":"proposals"},"enabled":true,
                           "selectable":["communication_style","interests"]});
        let mut confirmed = apply(3);
        confirmed["action"]["change"] = learning(automatic());
        for (sent, answer) in [
            (request(json!({"kind":"show_learning"})), reply(3, shown)),
            (
                preview(3, learning(automatic())),
                reply(3, learning_review(automatic(), false)),
            ),
            (
                preview(3, json!({"kind":"learning"})),
                reply(3, learning_review(json!({"mode":"off"}), true)),
            ),
            (confirmed, reply(4, applied(4, false))),
            (
                preview(3, learning(automatic())),
                reply(3, json!({"kind":"refused","reason":"not_supported"})),
            ),
        ] {
            let typed: AssistantPersonaEditorRequest =
                serde_json::from_value(sent.clone()).map_err(ctx("request"))?;
            assert_eq!(
                serde_json::to_value(&typed).map_err(ctx("encode request"))?,
                sent
            );
            let bound: AssistantPersonaEditorReply =
                serde_json::from_value(answer.clone()).map_err(ctx("reply"))?;
            bound.validate_for(&typed).map_err(ctx("valid reply"))?;
            assert_eq!(
                serde_json::to_value(&bound).map_err(ctx("encode reply"))?,
                answer
            );
        }
        Ok(())
    }

    #[test]
    fn automatic_learning_names_its_allowed_fields() -> TestResult {
        for choice in [
            json!({"mode":"off"}),
            json!({"mode":"proposals"}),
            automatic(),
            json!({"mode":"automatic","automatic_fields":["interests","communication_style"]}),
        ] {
            assert!(valid(preview(3, learning(choice)))?);
        }
        for choice in [
            json!({"mode":"automatic"}),
            json!({"mode":"off","automatic_fields":["interests"]}),
            json!({"mode":"proposals","automatic_fields":["interests"]}),
            json!({"mode":"automatic","automatic_fields":["interests","interests"]}),
            json!({"mode":"automatic","automatic_fields":["self_description"]}),
            json!({"mode":"automatic","automatic_fields":["working_style"]}),
        ] {
            assert!(!valid(preview(3, learning(choice)))?);
        }
        Ok(())
    }

    #[test]
    fn a_learning_review_belongs_only_to_a_learning_choice() -> TestResult {
        let own = preview(3, learning(automatic()));
        assert!(!accepts(own.clone(), reply(3, review()))?);
        assert!(!accepts(
            preview(3, set_name("Mira")),
            reply(3, learning_review(automatic(), false))
        )?);
        for wrong in [
            learning_review(json!({"mode":"off"}), false),
            learning_review(automatic(), true),
        ] {
            assert!(!accepts(own.clone(), reply(3, wrong))?);
        }
        let mut closed = reply(3, learning_review(automatic(), false));
        closed["writable"] = json!(false);
        assert!(!accepts(own.clone(), closed)?);
        assert!(!accepts(
            own,
            reply(4, learning_review(automatic(), false))
        )?);
        Ok(())
    }

    #[test]
    fn a_reply_is_bound_to_its_exact_selection_and_time() -> TestResult {
        let shown = json!({"kind":"view","fields":[]});
        let show = request(json!({"kind":"show"}));
        assert!(accepts(show.clone(), reply(0, shown.clone()))?);
        let mut foreign = reply(0, shown.clone());
        foreign["instance"]["key"]["instance_id"] = json!("assistant-2");
        assert!(!accepts(show.clone(), foreign)?);
        let mut definition = reply(0, shown.clone());
        definition["definition"]["digest"] = json!("ac".repeat(32));
        assert!(!accepts(show.clone(), definition)?);
        for (field, value) in [
            ("config_revision", json!(6)),
            ("grant_revision", json!(3)),
            ("expires_at", json!("2026-01-02T10:01:31Z")),
            ("expires_at", json!("2026-01-02T10:00:00Z")),
        ] {
            let mut other = reply(0, shown.clone());
            other[field] = value;
            assert!(!accepts(show.clone(), other)?);
        }
        Ok(())
    }

    #[test]
    fn unknown_keys_are_refused_even_in_an_empty_variant() {
        let decoded =
            |value: Value| serde_json::from_value::<AssistantPersonaEditorRequest>(value).is_ok();
        assert!(decoded(request(json!({"kind":"show"}))));
        assert!(!decoded(request(json!({"kind":"show","path":"x"}))));
        let mut top = request(json!({"kind":"show"}));
        top["actor"] = json!("owner");
        assert!(!decoded(top));
        let mut action = apply(3);
        action["action"]["tool"] = json!("x");
        assert!(!decoded(action));
        let mut edit = preview(3, set_name("Mira"));
        edit["action"]["change"]["fields"][0]["edit"] = json!({"kind":"inherit","value":1});
        assert!(!decoded(edit));
        assert!(
            serde_json::from_value::<AssistantPersonaEditorReply>(reply(
                3,
                json!({"kind":"conflict","revision":4})
            ))
            .is_err()
        );
    }

    #[test]
    fn an_apply_needs_an_exact_review_and_request_id() -> TestResult {
        assert!(valid(apply(3))?);
        assert!(!valid(apply(u64::MAX))?);
        assert!(!valid(preview(u64::MAX, set_name("Mira")))?);
        for (field, value) in [
            ("review", json!("CD".repeat(32))),
            ("review", json!("cd".repeat(31))),
            ("request_id", json!("")),
            ("request_id", json!("a/b")),
        ] {
            let mut wrong = apply(3);
            wrong["action"][field] = value;
            assert!(!valid(wrong)?);
        }
        let mut missing = apply(3);
        if let Some(action) = missing["action"].as_object_mut() {
            action.remove("request_id");
        }
        assert!(serde_json::from_value::<AssistantPersonaEditorRequest>(missing).is_err());
        Ok(())
    }

    #[test]
    fn a_result_is_new_and_fresh_or_an_explicit_replay() -> TestResult {
        assert!(accepts(apply(3), reply(4, applied(4, false)))?);
        assert!(!accepts(apply(3), reply(5, applied(5, false)))?);
        assert!(!accepts(apply(3), reply(5, applied(4, false)))?);
        assert!(!accepts(apply(3), reply(3, applied(4, true)))?);
        let mut stale = apply(3);
        stale["action"]["review_until"] = json!("2026-01-02T09:59:00Z");
        assert!(!accepts(stale.clone(), reply(4, applied(4, false)))?);
        assert!(accepts(stale, reply(7, applied(4, true)))?);
        let mut read_only = reply(4, applied(4, false));
        read_only["writable"] = json!(false);
        assert!(!accepts(apply(3), read_only)?);
        assert!(accepts(apply(3), reply(4, json!({"kind":"conflict"})))?);
        assert!(!accepts(apply(3), reply(3, json!({"kind":"conflict"})))?);
        assert!(accepts(apply(3), reply(3, json!({"kind":"unchanged"})))?);
        assert!(!accepts(apply(3), reply(4, json!({"kind":"unchanged"})))?);
        assert!(accepts(apply(3), reply(3, json!({"kind":"protected"})))?);
        assert!(!accepts(
            request(json!({"kind":"show"})),
            reply(3, json!({"kind":"protected"}))
        )?);
        Ok(())
    }

    #[test]
    fn every_value_fits_its_own_field() -> TestResult {
        let edit = |field: &str, value: Value| {
            preview(
                3,
                json!({"kind":"edit","fields":[
                    {"field":field,"edit":{"kind":"set","value":value}}
                ]}),
            )
        };
        let text = |text: String| json!({"kind":"text","text":text});
        let list = |count: usize| {
            let labels: Vec<String> = (0..count).map(|i| format!("label {i}")).collect();
            json!({"kind":"labels","labels":labels})
        };
        for (field, value) in [
            ("self_description", text("ä".repeat(1024))),
            ("language", text("ä".repeat(96))),
            ("pronouns", list(0)),
            ("interests", list(16)),
            (
                "age",
                json!({"kind":"age","age":{"mode":"fixed","years":9999}}),
            ),
            (
                "age",
                json!({"kind":"age","age":{"mode":"birth_date","birth_date":"0001-01-01",
                       "time_zone":"America/Argentina/Buenos_Aires"}}),
            ),
        ] {
            assert!(valid(edit(field, value))?, "{field}");
        }
        for (field, value) in [
            ("name", list(1)),
            ("name", text("Mira\u{202e}".into())),
            ("traits", text("calm".into())),
            ("initiative", text("reactive".into())),
            ("self_description", text("ä".repeat(1025))),
            ("humor", text("ä".repeat(97))),
            ("traits", list(17)),
            ("traits", json!({"kind":"labels","labels":["calm","calm"]})),
            (
                "age",
                json!({"kind":"age","age":{"mode":"fixed","years":10_000}}),
            ),
            (
                "age",
                json!({"kind":"age","age":{"mode":"birth_date","birth_date":"2000-01-01",
                       "time_zone":"Europe//Berlin"}}),
            ),
        ] {
            assert!(!valid(edit(field, value))?, "{field}");
        }
        let mut twice = preview(3, set_name("Mira"));
        let first = twice["action"]["change"]["fields"][0].clone();
        twice["action"]["change"]["fields"] = json!([first, first]);
        assert!(!valid(twice)?);
        assert!(!valid(preview(3, json!({"kind":"edit","fields":[]})))?);
        Ok(())
    }

    #[test]
    fn a_leap_day_birthday_is_possible_and_other_impossible_days_are_not() {
        for (month, day, possible) in [
            (2, 29, true),
            (2, 30, false),
            (4, 31, false),
            (0, 1, false),
            (13, 1, false),
            (1, 200, false),
        ] {
            assert_eq!(AssistantPersonaMonthDay { month, day }.valid(), possible);
        }
    }

    #[test]
    fn restore_and_import_stay_in_their_bounds() -> TestResult {
        let restore = |revision: u64| preview(3, json!({"kind":"restore","revision":revision}));
        assert!(valid(restore(0))?);
        assert!(valid(restore(2))?);
        assert!(!valid(restore(3))?);
        let unchanged = reply(3, json!({"kind":"unchanged"}));
        assert!(!accepts(restore(2), unchanged)?);
        let mut empty = review();
        empty["changes"] = json!([]);
        empty["name_becomes_visible"] = json!(false);
        assert!(accepts(restore(2), reply(3, empty.clone()))?);
        assert!(!accepts(preview(3, set_name("Mira")), reply(3, empty))?);

        let toml = |text: String| preview(3, json!({"kind":"import_toml","text":text}));
        assert!(valid(toml(
            "ä".repeat(ASSISTANT_PERSONA_DOCUMENT_BYTES / 2)
        ))?);
        assert!(!valid(toml(
            "ä".repeat(ASSISTANT_PERSONA_DOCUMENT_BYTES / 2 + 1)
        ))?);
        assert!(!valid(toml(" \n".into()))?);
        let markdown = |identity: usize, user: usize| {
            preview(
                3,
                json!({"kind":"import_markdown","identity":"a".repeat(identity),
                       "user":"b".repeat(user)}),
            )
        };
        assert!(valid(markdown(ASSISTANT_PERSONA_DOCUMENT_BYTES - 1, 1))?);
        assert!(!valid(markdown(ASSISTANT_PERSONA_DOCUMENT_BYTES, 1))?);
        assert!(!valid(preview(3, json!({"kind":"import_markdown"})))?);

        let mut unmapped = review();
        unmapped["unmapped"] = json!([{"document":"toml","text":"other = 1"}]);
        assert!(accepts(toml("x = 1".into()), reply(3, unmapped.clone()))?);
        assert!(!accepts(
            preview(3, set_name("Mira")),
            reply(3, unmapped.clone())
        )?);
        unmapped["unmapped"][0]["text"] = json!("a".repeat(513));
        assert!(!accepts(toml("x = 1".into()), reply(3, unmapped))?);
        Ok(())
    }

    #[test]
    fn history_is_bounded_and_has_no_gap() -> TestResult {
        let ask = |before: Option<u64>| {
            let mut action = json!({"kind":"history"});
            if let Some(before) = before {
                action["before"] = json!(before);
            }
            request(action)
        };
        assert!(accepts(ask(None), reply(3, history(&[3, 2], Some(2))))?);
        assert!(accepts(ask(Some(2)), reply(3, history(&[1, 0], None)))?);
        assert!(accepts(
            ask(Some(9)),
            reply(3, history(&[3, 2, 1, 0], None))
        )?);
        for wrong in [
            history(&[], None),
            history(&[3, 1], Some(1)),
            history(&[3, 3], Some(3)),
            history(&[2, 1], Some(1)),
            history(&[3, 2], None),
            history(&[3, 2, 1, 0], Some(0)),
        ] {
            assert!(!accepts(ask(None), reply(3, wrong))?);
        }
        assert!(!valid(ask(Some(0)))?);
        let long: Vec<u64> = (3..=12).rev().collect();
        assert!(accepts(ask(None), reply(12, history(&long, Some(3))))?);
        let longer: Vec<u64> = (2..=12).rev().collect();
        assert!(!accepts(ask(None), reply(12, history(&longer, Some(2))))?);

        let mut restored = history(&[3], Some(3));
        restored["rows"][0]["source"] = json!("restore");
        assert!(!accepts(ask(None), reply(3, restored.clone()))?);
        restored["rows"][0]["restored_revision"] = json!(1);
        assert!(accepts(ask(None), reply(3, restored.clone()))?);
        restored["rows"][0]["restored_revision"] = json!(3);
        assert!(!accepts(ask(None), reply(3, restored))?);
        let mut future = history(&[3], Some(3));
        future["rows"][0]["recorded_at"] = json!("2026-01-02T10:00:01Z");
        assert!(!accepts(ask(None), reply(3, future))?);
        Ok(())
    }

    #[test]
    fn learned_differences_use_a_valid_slot_once() -> TestResult {
        let ask = request(json!({"kind":"history"}));
        let learned = |changes: Value| {
            let mut page = history(&[3], Some(3));
            page["rows"][0]["source"] = json!("learned");
            page["rows"][0]["changes"] = json!([]);
            page["rows"][0]["learned_changes"] = changes;
            reply(3, page)
        };
        let row = json!({"slot":{"field":"interests","scope":"instance"},"current":"music"});
        assert!(accepts(ask.clone(), learned(json!([row])))?);
        assert!(!accepts(ask.clone(), learned(json!([row, row])))?);
        for wrong in [
            json!({"slot":{"field":"interests","scope":"plan"},"current":"music"}),
            json!({"slot":{"field":"interests","scope":"instance"},"current":"formal"}),
            json!({"slot":{"field":"interests","scope":"instance"}}),
        ] {
            assert!(!accepts(ask.clone(), learned(json!([wrong])))?);
        }
        Ok(())
    }

    #[test]
    fn duplicate_rows_and_a_wrong_export_digest_are_refused() -> TestResult {
        let show = request(json!({"kind":"show"}));
        let row = json!({"field":"humor","origin":"unset"});
        let view = |rows: Value| reply(3, json!({"kind":"view","fields":rows}));
        assert!(accepts(show.clone(), view(json!([row])))?);
        assert!(!accepts(show.clone(), view(json!([row, row])))?);
        assert!(!accepts(
            show,
            view(json!([{"field":"humor","origin":"owner"}]))
        )?);
        let export = request(json!({"kind":"export"}));
        let wrong = json!({"kind":"exported","toml":"[persona]\n",
                           "digest":ContentDigest::of(b"[persona]")});
        assert!(!accepts(export, reply(3, wrong))?);
        Ok(())
    }

    #[test]
    fn a_language_names_one_address_value_once() -> TestResult {
        let labels = json!({"kind":"labels","labels":["sie","ihr"]});
        let text = json!({"kind":"text","text":"Freundin"});
        let show = request(json!({"kind":"show"}));
        let view = |rows: Value| reply(3, json!({"kind":"view","fields":rows}));
        let row = |field: &str, language: &str, value: &Value| json!({"field":field,"language":language,"origin":"owner","value":value});
        let general = json!({"field":"pronouns","origin":"owner","value":labels});
        assert!(accepts(
            show.clone(),
            view(json!([
                general,
                row("pronouns", "de", &labels),
                row("pronouns", "de-AT", &labels),
                row("form_of_address", "de", &text),
                row("user_form_of_address", "zh-Hant-TW", &text),
            ]))
        )?);
        let long = format!("de{}", "-abcdefgh".repeat(4));
        for wrong in [
            json!([
                row("pronouns", "de", &labels),
                row("pronouns", "DE", &labels)
            ]),
            json!([row("humor", "de", &text)]),
            json!([row("name", "de", &text)]),
            json!([row("pronouns", "auto", &labels)]),
            json!([row("pronouns", "", &labels)]),
            json!([row("pronouns", "de-", &labels)]),
            json!([row("pronouns", &long, &labels)]),
        ] {
            assert!(!accepts(show.clone(), view(wrong))?);
        }

        let changed = |rows: Value| {
            let mut review = review();
            review["changes"] = rows;
            review["name_becomes_visible"] = json!(false);
            reply(3, review)
        };
        let change =
            |field: &str, language: &str| json!({"field":field,"language":language,"current":text});
        let ask = preview(3, json!({"kind":"import_toml","text":"[persona]\n"}));
        assert!(accepts(
            ask.clone(),
            changed(json!([
                {"field":"form_of_address","current":text},
                change("form_of_address", "de"),
                change("form_of_address", "fr"),
            ]))
        )?);
        for wrong in [
            json!([
                change("form_of_address", "de"),
                change("form_of_address", "De")
            ]),
            json!([change("humor", "de")]),
        ] {
            assert!(!accepts(ask.clone(), changed(wrong))?);
        }
        Ok(())
    }

    #[test]
    fn row_limits_cover_every_language_of_both_sides() -> TestResult {
        let tag = |i: usize| format!("aa-{i}");
        let show = request(json!({"kind":"show"}));
        let view = |languages: usize| {
            let rows: Vec<Value> = (0..languages)
                .flat_map(|i| {
                    ["pronouns", "form_of_address", "user_form_of_address"]
                        .map(|field| json!({"field":field,"language":tag(i),"origin":"unset"}))
                })
                .collect();
            reply(3, json!({"kind":"view","fields":rows}))
        };
        // 64 rows are allowed, and 21 languages use 63 of them.
        assert!(accepts(show.clone(), view(21))?);
        assert!(!accepts(show, view(22))?);
        let rows = |count: usize| -> TestResult<Vec<AssistantPersonaDifference>> {
            (0..count)
                .map(|i| {
                    serde_json::from_value(json!({
                        "field":"form_of_address","language":tag(i),
                        "previous":{"kind":"text","text":"A"},
                    }))
                    .map_err(ctx("difference"))
                })
                .collect()
        };
        assert!(differences_valid(&rows(MAX_DIFFERENCES)?));
        assert!(!differences_valid(&rows(MAX_DIFFERENCES + 1)?));
        Ok(())
    }

    #[test]
    fn a_row_without_a_language_keeps_its_bytes() -> TestResult {
        let old = r#"{"field":"pronouns","origin":"unset"}"#;
        let row: AssistantPersonaFieldRow = serde_json::from_str(old).map_err(ctx("row"))?;
        assert!(row.language.is_none());
        assert_eq!(serde_json::to_string(&row).map_err(ctx("encode"))?, old);
        let old = r#"{"field":"humor","current":{"kind":"text","text":"dry"}}"#;
        let row: AssistantPersonaDifference =
            serde_json::from_str(old).map_err(ctx("difference"))?;
        assert!(row.language.is_none());
        assert_eq!(serde_json::to_string(&row).map_err(ctx("encode"))?, old);
        Ok(())
    }
}
