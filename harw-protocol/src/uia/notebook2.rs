//! Complete personal notes with title, tags, checklist, pin and archive. No
//! actor, owner, tenant, file path, note author, schedule expression or link
//! target can enter a request. A linked schedule is only stopped or kept on
//! its reviewed note revision, never created, resumed or widened here.

use std::num::NonZeroU64;

use harw_types::ContentDigest;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, AssistantNoteAuthor, DefinitionRef, UiaProtocolError,
    automation::{AssistantAutomationKind, AssistantAutomationStatus},
    scope_id,
    workbench::{ASSISTANT_NOTE_BYTES, id_valid, text_valid},
};

/// Longest validity of a host review in every reviewed personal domain.
pub const ASSISTANT_DOMAIN_REVIEW_SECS: i64 = 90;
pub const ASSISTANT_NOTEBOOK2_PAGE: usize = 20;
pub const ASSISTANT_NOTE_TAGS: usize = 16;
pub const ASSISTANT_NOTE_CHECKLIST: usize = 64;
pub const ASSISTANT_NOTE_SCHEDULES: usize = 32;
pub const ASSISTANT_NOTE_LINKS: usize = 16;
pub const ASSISTANT_NOTE_RELATIONS: usize = 64;
const MAX_OFFSET: u16 = 512;
const TITLE_BYTES: usize = 256;
const TAG_BYTES: usize = 64;
const EXCERPT_BYTES: usize = 320;

/// A review handle or host-issued row handle, 64 lowercase hex digits.
pub(super) fn token(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// Ends after the check and at most one review window later.
pub(super) fn fresh(until: Timestamp, checked_at: Timestamp) -> bool {
    until > checked_at
        && until.duration_since(checked_at)
            <= SignedDuration::from_secs(ASSISTANT_DOMAIN_REVIEW_SECS)
}

/// Only a full page can have a successor, exactly at its end.
pub(super) fn page(offset: u16, rows: usize, next: Option<u16>, size: usize, max: u16) -> bool {
    let end = usize::from(offset).saturating_add(rows);
    rows <= size
        && end <= usize::from(max)
        && next.is_none_or(|value| rows == size && usize::from(value) == end && value < max)
}

pub(super) fn digest_set(value: &ContentDigest) -> bool {
    value.as_bytes() != &[0; 32]
}

/// `text_valid` on its own accepts blank text.
pub(super) fn filled(value: &str, max: usize, multiline: bool) -> bool {
    text_valid(value, max, multiline) && !value.trim().is_empty()
}

/// Every caller checks the small fixed list bound first.
pub(super) fn distinct<T: PartialEq>(rows: &[T]) -> bool {
    rows.iter()
        .enumerate()
        .all(|(index, row)| !rows[..index].contains(row))
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantChecklistItem {
    pub text: String,
    pub done: bool,
}

/// The text is required even for a pure checklist, as in the stored note.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantNoteContent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checklist: Vec<AssistantChecklistItem>,
}

fn title_valid(title: Option<&str>) -> bool {
    title.is_none_or(|text| filled(text, TITLE_BYTES, false))
}

fn tags_valid(tags: &[String]) -> bool {
    tags.len() <= ASSISTANT_NOTE_TAGS && tags.iter().all(|tag| filled(tag, TAG_BYTES, false))
}

impl AssistantNoteContent {
    fn valid(&self) -> bool {
        title_valid(self.title.as_deref())
            && filled(&self.text, ASSISTANT_NOTE_BYTES, true)
            && tags_valid(&self.tags)
            && self.checklist.len() <= ASSISTANT_NOTE_CHECKLIST
            && self
                .checklist
                .iter()
                .all(|item| filled(&item.text, 256, false))
    }
}

/// What happens to active schedules that use the note as their source.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantScheduleChoice {
    /// Stop every listed schedule with the change.
    Cancel,
    /// Keep the schedules on the reviewed note revision. This widens no
    /// source, target, interval or end.
    Detach,
}

// Braces on variants without data make serde refuse unknown fields there
// too. A plain unit variant of a tagged enum silently ignores them.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantNotebook2Edit {
    Save { content: AssistantNoteContent },
    Check { index: u16, done: bool },
    Archive { archived: bool },
    Pin { pinned: bool },
    Delete {},
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantNotebook2Change {
    pub id: String,
    /// Zero creates a new note and is valid only with `Save`. IDs never
    /// revive tombstones.
    pub expected: u64,
    pub edit: AssistantNotebook2Edit,
    /// None means that no choice was made. The host then refuses a change
    /// that affects active schedules and lists them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedules: Option<AssistantScheduleChoice>,
}

impl AssistantNotebook2Change {
    /// The same check that the request applies, so an editor can refuse a
    /// draft while its author still sees it.
    #[must_use]
    pub fn valid(&self) -> bool {
        use AssistantNotebook2Edit as E;
        id_valid(&self.id)
            && self.expected != u64::MAX
            && (self.expected > 0
                || (matches!(self.edit, E::Save { .. }) && self.schedules.is_none()))
            && match &self.edit {
                E::Save { content } => content.valid() && distinct(&content.tags),
                E::Check { index, .. } => usize::from(*index) < ASSISTANT_NOTE_CHECKLIST,
                E::Archive { .. } | E::Pin { .. } | E::Delete {} => true,
            }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantNotebook2Action {
    List {
        query: String,
        /// Also include archived notes, as in the first notebook version.
        archived: bool,
        offset: u16,
    },
    Get {
        id: String,
    },
    /// Notes and topics linked with this note.
    Relations {
        id: String,
    },
    Preview {
        change: AssistantNotebook2Change,
    },
    /// Repeats the exact previewed change.
    Apply {
        change: AssistantNotebook2Change,
        review: String,
        review_until: Timestamp,
    },
}

impl AssistantNotebook2Action {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantNotebook2Request {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Obtained on the first page, then bound to every other action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantNotebook2Action,
}

impl AssistantNotebook2Request {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantNotebook2Action as A;
        self.instance.validate()?;
        self.definition.validate()?;
        let bound = self.sharing_revision.is_some();
        let valid = match &self.action {
            A::List { query, offset, .. } => {
                *offset <= MAX_OFFSET && (*offset == 0 || bound) && text_valid(query, 256, false)
            }
            A::Get { id } | A::Relations { id } => bound && id_valid(id),
            A::Preview { change } => bound && change.valid(),
            A::Apply { change, review, .. } => bound && change.valid() && token(review),
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

/// An active schedule that uses this note as its source.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLinkedSchedule {
    pub id: String,
    pub revision: u64,
    pub kind: AssistantAutomationKind,
    pub status: AssistantAutomationStatus,
    /// None if no next time is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_due: Option<Timestamp>,
    /// A run is reserved or its publication is pending.
    pub busy: bool,
}

fn schedules_valid(rows: &[AssistantLinkedSchedule]) -> bool {
    rows.len() <= ASSISTANT_NOTE_SCHEDULES
        && rows.iter().enumerate().all(|(index, row)| {
            id_valid(&row.id)
                && row.revision > 0
                && (row.status.active() || row.busy)
                && !rows[..index].iter().any(|other| other.id == row.id)
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantNoteLinkKind {
    Memory,
    Job,
    Goal,
    Task,
    Evidence,
}

/// Ordered by severity, a withdrawn source is the most severe state.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantNoteLinkState {
    Current,
    /// The source was corrected after it was linked.
    NeedsReview,
    /// The source was forgotten, so the link no longer names it.
    Withdrawn,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantNoteRelationKind {
    Note,
    Topic,
}

/// Another entry that points to the note, or a note that it points to.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantNoteRelation {
    pub kind: AssistantNoteRelationKind,
    pub id: String,
    pub incoming: bool,
    pub state: AssistantNoteLinkState,
}

fn relations_valid(rows: &[AssistantNoteRelation]) -> bool {
    rows.len() <= ASSISTANT_NOTE_RELATIONS
        && rows.iter().enumerate().all(|(index, row)| {
            id_valid(&row.id)
                && row.state != AssistantNoteLinkState::Withdrawn
                && (row.incoming || row.kind == AssistantNoteRelationKind::Note)
                && !rows[..index].iter().any(|other| {
                    other.kind == row.kind && other.id == row.id && other.incoming == row.incoming
                })
        })
}

fn no_removed(count: &u16) -> bool {
    *count == 0
}

/// One typed link pinned to a source revision. Following it needs the right
/// of the target domain.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantNoteLink {
    pub kind: AssistantNoteLinkKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Linked source revision. None if unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// Current source revision. None if unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_revision: Option<u64>,
    pub state: AssistantNoteLinkState,
}

impl AssistantNoteLink {
    fn valid(&self) -> bool {
        use AssistantNoteLinkState as S;
        let changed = self
            .revision
            .zip(self.current_revision)
            .map(|(linked, current)| linked != current);
        match self.state {
            S::Withdrawn => self.target.is_none(),
            S::Current => self.target.as_deref().is_some_and(scope_id) && changed != Some(true),
            S::NeedsReview => self.target.as_deref().is_some_and(scope_id) && changed == Some(true),
        }
    }
}

/// The row names the most severe state, and none without links.
fn links_valid(links: &[AssistantNoteLink], reported: Option<AssistantNoteLinkState>) -> bool {
    let worst = links
        .iter()
        .map(|link| link.state)
        .max_by_key(|state| *state as u8);
    links.len() <= ASSISTANT_NOTE_LINKS
        && links.iter().all(AssistantNoteLink::valid)
        && worst == reported
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantNotebook2Row {
    pub id: String,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub excerpt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub checklist_total: u16,
    pub checklist_done: u16,
    pub author: AssistantNoteAuthor,
    pub updated_at: Timestamp,
    pub archived: bool,
    pub pinned: bool,
    /// The current grant and the note itself permit a reviewed change.
    pub editable: bool,
    /// Active schedules that use this note.
    pub schedules: u16,
    /// Most severe link state. None if the host reported no links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_state: Option<AssistantNoteLinkState>,
}

impl AssistantNotebook2Row {
    fn valid(&self, checked_at: Timestamp, writable: bool) -> bool {
        id_valid(&self.id)
            && self.revision > 0
            && self.updated_at <= checked_at
            && title_valid(self.title.as_deref())
            && text_valid(&self.excerpt, EXCERPT_BYTES, true)
            && tags_valid(&self.tags)
            && self.checklist_done <= self.checklist_total
            && usize::from(self.checklist_total) <= ASSISTANT_NOTE_CHECKLIST
            && usize::from(self.schedules) <= ASSISTANT_NOTE_SCHEDULES
            && (writable || !self.editable)
    }

    fn describes(
        &self,
        content: &AssistantNoteContent,
        schedules: &[AssistantLinkedSchedule],
    ) -> bool {
        self.title == content.title
            && self.tags == content.tags
            && usize::from(self.checklist_total) == content.checklist.len()
            && usize::from(self.checklist_done)
                == content.checklist.iter().filter(|item| item.done).count()
            && usize::from(self.schedules) == schedules.len()
            && content.text.starts_with(&self.excerpt)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantNotebook2Result {
    Notes {
        rows: Vec<AssistantNotebook2Row>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
    },
    Note {
        note: Box<AssistantNotebook2Row>,
        content: AssistantNoteContent,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        schedules: Vec<AssistantLinkedSchedule>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        links: Vec<AssistantNoteLink>,
    },
    Relations {
        id: String,
        rows: Vec<AssistantNoteRelation>,
        /// Links to notes that were deleted.
        #[serde(default, skip_serializing_if = "no_removed")]
        removed: u16,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        more: bool,
    },
    Review {
        review: String,
        review_until: Timestamp,
        /// Schedules to which the made choice applies.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        schedules: Vec<AssistantLinkedSchedule>,
    },
    /// Nothing was changed. The owner must first cancel or detach these.
    ChoiceRequired {
        id: String,
        schedules: Vec<AssistantLinkedSchedule>,
    },
    Applied {
        id: String,
        revision: u64,
        current_revision: u64,
        /// Stored receipt for the note and its schedules together.
        receipt: ContentDigest,
        replay: bool,
        deleted: bool,
    },
    Conflict {
        id: String,
        /// None if the note does not exist.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current_revision: Option<u64>,
    },
    Protected {
        id: String,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantNotebook2Reply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub checked_at: Timestamp,
    /// End of the current grant, not of this reply.
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantNotebook2Result,
}

impl AssistantNotebook2Reply {
    pub fn validate_for(
        &self,
        request: &AssistantNotebook2Request,
    ) -> Result<(), UiaProtocolError> {
        use AssistantNotebook2Action as A;
        use AssistantNotebook2Result as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.sharing_revision)
            || self.checked_at >= self.expires_at
            || (matches!(request.action, A::Preview { .. } | A::Apply { .. }) && !self.writable)
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (
                A::List {
                    offset, archived, ..
                },
                R::Notes { rows, next_offset },
            ) => {
                page(
                    *offset,
                    rows.len(),
                    *next_offset,
                    ASSISTANT_NOTEBOOK2_PAGE,
                    MAX_OFFSET,
                ) && rows.iter().enumerate().all(|(index, row)| {
                    row.valid(self.checked_at, self.writable)
                        && (*archived || !row.archived)
                        && !rows[..index].iter().any(|other| other.id == row.id)
                })
            }
            (
                A::Get { id },
                R::Note {
                    note,
                    content,
                    schedules,
                    links,
                },
            ) => {
                &note.id == id
                    && note.valid(self.checked_at, self.writable)
                    && content.valid()
                    && schedules_valid(schedules)
                    && links_valid(links, note.link_state)
                    && note.describes(content, schedules)
            }
            (
                A::Preview { change },
                R::Review {
                    review,
                    review_until,
                    schedules,
                },
            ) => {
                token(review)
                    && fresh(*review_until, self.checked_at)
                    && *review_until <= self.expires_at
                    && schedules_valid(schedules)
                    // A create has no choice and therefore no schedules.
                    && (schedules.is_empty() || change.schedules.is_some())
            }
            (
                A::Preview { change } | A::Apply { change, .. },
                R::ChoiceRequired { id, schedules },
            ) => {
                id == &change.id
                    && change.expected > 0
                    && change.schedules.is_none()
                    && !schedules.is_empty()
                    && schedules_valid(schedules)
            }
            (
                A::Apply {
                    change,
                    review_until,
                    ..
                },
                R::Applied {
                    id,
                    revision,
                    current_revision,
                    receipt,
                    replay,
                    deleted,
                },
            ) => {
                let delete = matches!(change.edit, AssistantNotebook2Edit::Delete {});
                id == &change.id
                    && *revision == change.expected + 1
                    && current_revision >= revision
                    && (*replay || revision == current_revision)
                    && (revision != current_revision || *deleted == delete)
                    && (!delete || *deleted)
                    && digest_set(receipt)
                    && (*replay || fresh(*review_until, self.checked_at))
            }
            (
                A::Preview { change } | A::Apply { change, .. },
                R::Conflict {
                    id,
                    current_revision,
                },
            ) => id == &change.id && current_revision.is_none_or(|revision| revision > 0),
            (A::Preview { change } | A::Apply { change, .. }, R::Protected { id }) => {
                id == &change.id
            }
            (
                A::Relations { id },
                R::Relations {
                    id: found,
                    rows,
                    removed,
                    more,
                },
            ) => {
                found == id
                    && relations_valid(rows)
                    && usize::from(*removed) <= ASSISTANT_NOTE_LINKS
                    && (!*more || rows.len() == ASSISTANT_NOTE_RELATIONS)
            }
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    fn select(action: AssistantNotebook2Action) -> TestResult<AssistantNotebook2Request> {
        Ok(serde_json::from_value(json!({
            "instance": {
                "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1u8;32],"tenant":"t","user_id":"account"},"instance_id":"one"},
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "sharing_revision":7, "action":action
        }))?)
    }

    fn result(
        request: &AssistantNotebook2Request,
        result: AssistantNotebook2Result,
    ) -> TestResult<AssistantNotebook2Reply> {
        Ok(AssistantNotebook2Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or("revision")?,
            checked_at: Timestamp::UNIX_EPOCH,
            expires_at: Timestamp::MAX,
            writable: true,
            result,
        })
    }

    fn content() -> AssistantNoteContent {
        AssistantNoteContent {
            title: Some("Trip".into()),
            text: "Pack\nbags".into(),
            tags: vec!["travel".into()],
            checklist: vec![
                AssistantChecklistItem {
                    text: "passport".into(),
                    done: true,
                },
                AssistantChecklistItem {
                    text: "ticket".into(),
                    done: false,
                },
            ],
        }
    }

    fn save(expected: u64) -> AssistantNotebook2Change {
        AssistantNotebook2Change {
            id: "trip".into(),
            expected,
            edit: AssistantNotebook2Edit::Save { content: content() },
            schedules: None,
        }
    }

    fn apply(change: AssistantNotebook2Change) -> TestResult<AssistantNotebook2Request> {
        select(AssistantNotebook2Action::Apply {
            change,
            review: "cd".repeat(32),
            review_until: at(90)?,
        })
    }

    fn row() -> AssistantNotebook2Row {
        AssistantNotebook2Row {
            id: "trip".into(),
            revision: 3,
            title: Some("Trip".into()),
            excerpt: "Pack".into(),
            tags: vec!["travel".into()],
            checklist_total: 2,
            checklist_done: 1,
            author: AssistantNoteAuthor::Owner,
            updated_at: Timestamp::UNIX_EPOCH,
            archived: false,
            pinned: true,
            editable: true,
            schedules: 1,
            link_state: Some(AssistantNoteLinkState::NeedsReview),
        }
    }

    fn schedule() -> AssistantLinkedSchedule {
        AssistantLinkedSchedule {
            id: "reminder".into(),
            revision: 1,
            kind: AssistantAutomationKind::Reminder,
            status: AssistantAutomationStatus::Scheduled,
            next_due: None,
            busy: false,
        }
    }

    fn link() -> AssistantNoteLink {
        AssistantNoteLink {
            kind: AssistantNoteLinkKind::Memory,
            target: Some("fact:deadline".into()),
            revision: Some(1),
            current_revision: Some(2),
            state: AssistantNoteLinkState::NeedsReview,
        }
    }

    fn applied(replay: bool) -> AssistantNotebook2Result {
        AssistantNotebook2Result::Applied {
            id: "trip".into(),
            revision: 3,
            current_revision: 3,
            receipt: ContentDigest::of(b"receipt"),
            replay,
            deleted: false,
        }
    }

    #[test]
    fn applied_change_is_bound_to_scope_revisions_and_review() -> TestResult {
        let request = apply(save(2))?;
        let answer = result(&request, applied(false))?;
        answer.validate_for(&request)?;
        let copy: AssistantNotebook2Request =
            serde_json::from_str(&serde_json::to_string(&request)?)?;
        assert!(copy == request);
        let copy: AssistantNotebook2Reply = serde_json::from_str(&serde_json::to_string(&answer)?)?;
        assert!(copy == answer);

        for field in ["actor", "owner", "tenant", "path", "capability"] {
            for pointer in ["", "/action", "/action/change", "/action/change/edit"] {
                let mut injected = json!(request);
                injected.pointer_mut(pointer).ok_or("object")?[field] = json!("other");
                assert!(serde_json::from_value::<AssistantNotebook2Request>(injected).is_err());
            }
        }
        let mut delete = save(2);
        delete.edit = AssistantNotebook2Edit::Delete {};
        let mut injected = json!(delete);
        assert_eq!(injected["edit"], json!({"kind":"delete"}));
        injected["edit"]["path"] = json!("/tmp/private");
        assert!(serde_json::from_value::<AssistantNotebook2Change>(injected).is_err());

        let mut unbound = request.clone();
        unbound.sharing_revision = None;
        assert!(unbound.validate().is_err());
        for field in ["config_revision", "grant_revision", "sharing_revision"] {
            let mut wrong = json!(answer);
            wrong[field] = json!(99);
            assert!(
                serde_json::from_value::<AssistantNotebook2Reply>(wrong)?
                    .validate_for(&request)
                    .is_err()
            );
        }
        let mut wrong = answer.clone();
        wrong.instance.key.scope.user_id = "other".into();
        assert!(wrong.validate_for(&request).is_err());
        let mut wrong = answer.clone();
        wrong.writable = false;
        assert!(wrong.validate_for(&request).is_err());
        for review in ["c".repeat(63), "CD".repeat(32)] {
            let bad = select(AssistantNotebook2Action::Apply {
                change: save(2),
                review,
                review_until: at(90)?,
            })?;
            assert!(bad.validate().is_err());
        }

        // Only the stored receipt may still be confirmed after the review.
        let mut late = answer;
        late.checked_at = at(500)?;
        assert!(late.validate_for(&request).is_err());
        late.result = applied(true);
        late.validate_for(&request)?;
        Ok(())
    }

    #[test]
    fn active_schedules_need_an_explicit_choice() -> TestResult {
        let review = |request: &AssistantNotebook2Request, seconds, schedules| {
            result(
                request,
                AssistantNotebook2Result::Review {
                    review: "cd".repeat(32),
                    review_until: at(seconds)?,
                    schedules,
                },
            )
        };
        let undecided = select(AssistantNotebook2Action::Preview { change: save(2) })?;
        review(&undecided, 90, vec![])?.validate_for(&undecided)?;
        assert!(
            review(&undecided, 91, vec![])?
                .validate_for(&undecided)
                .is_err()
        );
        assert!(
            review(&undecided, 90, vec![schedule()])?
                .validate_for(&undecided)
                .is_err()
        );
        let required = AssistantNotebook2Result::ChoiceRequired {
            id: "trip".into(),
            schedules: vec![schedule()],
        };
        result(&undecided, required.clone())?.validate_for(&undecided)?;
        let direct = apply(save(2))?;
        result(&direct, required.clone())?.validate_for(&direct)?;
        let empty = AssistantNotebook2Result::ChoiceRequired {
            id: "trip".into(),
            schedules: vec![],
        };
        assert!(result(&undecided, empty)?.validate_for(&undecided).is_err());

        let mut change = save(2);
        change.schedules = Some(AssistantScheduleChoice::Detach);
        let decided = select(AssistantNotebook2Action::Preview { change })?;
        review(&decided, 90, vec![schedule()])?.validate_for(&decided)?;
        assert!(
            review(&decided, 90, vec![schedule(), schedule()])?
                .validate_for(&decided)
                .is_err()
        );
        assert!(
            result(&decided, required.clone())?
                .validate_for(&decided)
                .is_err()
        );

        let mut create = save(0);
        let request = select(AssistantNotebook2Action::Preview {
            change: create.clone(),
        })?;
        request.validate()?;
        assert!(result(&request, required)?.validate_for(&request).is_err());
        create.schedules = Some(AssistantScheduleChoice::Cancel);
        assert!(
            select(AssistantNotebook2Action::Preview { change: create })?
                .validate()
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn note_detail_agrees_with_its_row_and_links() -> TestResult {
        let request = select(AssistantNotebook2Action::Get { id: "trip".into() })?;
        let note = |row, links| {
            result(
                &request,
                AssistantNotebook2Result::Note {
                    note: Box::new(row),
                    content: content(),
                    schedules: vec![schedule()],
                    links,
                },
            )
        };
        note(row(), vec![link()])?.validate_for(&request)?;
        let mut unlinked = row();
        unlinked.link_state = None;
        note(unlinked.clone(), vec![])?.validate_for(&request)?;
        assert!(note(row(), vec![])?.validate_for(&request).is_err());
        assert!(
            note(unlinked, vec![link()])?
                .validate_for(&request)
                .is_err()
        );
        for (field, value) in [
            ("title", json!("Other")),
            ("tags", json!([])),
            ("checklist_total", json!(3)),
            ("checklist_done", json!(2)),
            ("schedules", json!(0)),
            ("excerpt", json!("bags")),
            ("link_state", json!("current")),
        ] {
            let mut wrong = json!(row());
            wrong[field] = value;
            assert!(
                note(serde_json::from_value(wrong)?, vec![link()])?
                    .validate_for(&request)
                    .is_err()
            );
        }
        let mut withdrawn = link();
        withdrawn.state = AssistantNoteLinkState::Withdrawn;
        let mut severe = row();
        severe.link_state = Some(AssistantNoteLinkState::Withdrawn);
        assert!(
            note(severe.clone(), vec![withdrawn.clone()])?
                .validate_for(&request)
                .is_err()
        );
        withdrawn.target = None;
        note(severe, vec![link(), withdrawn])?.validate_for(&request)?;
        let mut unchanged = link();
        unchanged.current_revision = Some(1);
        assert!(
            note(row(), vec![unchanged])?
                .validate_for(&request)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn pages_and_note_content_are_bounded() -> TestResult {
        let request = select(AssistantNotebook2Action::List {
            query: String::new(),
            archived: false,
            offset: 0,
        })?;
        let rows = (0..ASSISTANT_NOTEBOOK2_PAGE)
            .map(|index| AssistantNotebook2Row {
                id: format!("n{index}"),
                ..row()
            })
            .collect::<Vec<_>>();
        let page = |rows, next_offset| {
            result(
                &request,
                AssistantNotebook2Result::Notes { rows, next_offset },
            )
        };
        page(rows.clone(), Some(20))?.validate_for(&request)?;
        assert!(
            page(rows.clone(), Some(19))?
                .validate_for(&request)
                .is_err()
        );
        let mut twice = rows.clone();
        twice[1] = twice[0].clone();
        assert!(page(twice, None)?.validate_for(&request).is_err());
        let mut hidden = rows.clone();
        hidden[0].archived = true;
        assert!(page(hidden, None)?.validate_for(&request).is_err());
        let mut read_only = page(rows.clone(), None)?;
        read_only.writable = false;
        assert!(read_only.validate_for(&request).is_err());
        let mut many = rows;
        many.push(row());
        assert!(page(many, None)?.validate_for(&request).is_err());

        let mut next = request;
        next.sharing_revision = None;
        next.validate()?;
        next.action = AssistantNotebook2Action::List {
            query: String::new(),
            archived: false,
            offset: 20,
        };
        assert!(next.validate().is_err());

        let refused = |edit: fn(&mut AssistantNoteContent)| -> TestResult<bool> {
            let mut content = content();
            edit(&mut content);
            let mut change = save(2);
            change.edit = AssistantNotebook2Edit::Save { content };
            Ok(select(AssistantNotebook2Action::Preview { change })?
                .validate()
                .is_err())
        };
        assert!(!refused(|_| ())?);
        assert!(refused(|note| note.text = "  ".into())?);
        assert!(refused(
            |note| note.text = "a".repeat(ASSISTANT_NOTE_BYTES + 1)
        )?);
        assert!(refused(|note| note.title = Some("a\nb".into()))?);
        assert!(refused(|note| note.tags.push("travel".into()))?);
        assert!(refused(|note| {
            note.tags = (0..17).map(|index| format!("t{index}")).collect();
        })?);
        assert!(refused(|note| {
            note.checklist = vec![note.checklist[0].clone(); ASSISTANT_NOTE_CHECKLIST + 1];
        })?);
        let mut tick = save(2);
        tick.edit = AssistantNotebook2Edit::Check {
            index: 64,
            done: true,
        };
        assert!(
            select(AssistantNotebook2Action::Preview { change: tick })?
                .validate()
                .is_err()
        );
        Ok(())
    }
}
