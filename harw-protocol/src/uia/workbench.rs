//! Explicitly enrolled, human-operated personal notebook. No raw action,
//! credential, file path, actor, scheduling expression or model-selected
//! authority is accepted by this channel.

use std::{collections::HashSet, num::NonZeroU64};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{AssistantInstanceRef, DefinitionRef, UiaProtocolError};

pub const ASSISTANT_WORKBENCH_PAGE: usize = 20;
pub const ASSISTANT_NOTE_BYTES: usize = 16 * 1024;
const MAX_OFFSET: u16 = 512;

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWorkbenchAction {
    List {
        query: String,
        archived: bool,
        offset: u16,
    },
    Get {
        id: String,
    },
    /// Zero creates a new note. A nonzero value edits the exact existing
    /// revision of an unprotected note. IDs never revive tombstones.
    Save {
        id: String,
        expected: u64,
        text: String,
    },
    Delete {
        id: String,
        expected: u64,
    },
    Scheduled {
        offset: u16,
    },
}

impl AssistantWorkbenchAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Save { .. } | Self::Delete { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkbenchRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Obtain the local owner's sharing revision on a read, then bind it
    /// explicitly to each edit and follow-up page.
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantWorkbenchAction,
}

pub(super) fn id_valid(id: &str) -> bool {
    (1..=80).contains(&id.len())
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub(super) fn text_valid(text: &str, max: usize, multiline: bool) -> bool {
    text.len() <= max && !text.chars().any(|ch| {
        (ch.is_control() && !(multiline && matches!(ch, '\n' | '\t')))
            || matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}')
    })
}

impl AssistantWorkbenchRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantWorkbenchAction::*;
        self.instance.validate()?;
        self.definition.validate()?;
        let valid = match &self.action {
            List { query, offset, .. } => *offset <= MAX_OFFSET && text_valid(query, 256, false),
            Scheduled { offset } => *offset <= MAX_OFFSET,
            Get { id } => id_valid(id),
            Save { id, expected, text } => {
                self.sharing_revision.is_some()
                    && id_valid(id)
                    && *expected != u64::MAX
                    && !text.trim().is_empty()
                    && text_valid(text, ASSISTANT_NOTE_BYTES, true)
            }
            Delete { id, expected } => {
                self.sharing_revision.is_some() && id_valid(id) && (1..u64::MAX).contains(expected)
            }
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantNoteAuthor {
    Owner,
    Assistant,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantNoteRow {
    pub id: String,
    pub revision: u64,
    pub title: Option<String>,
    pub excerpt: String,
    pub author: AssistantNoteAuthor,
    pub updated_at: Timestamp,
    pub archived: bool,
    pub pinned: bool,
    /// Editing this note requires the local operator path, e.g. because it
    /// supplies a scheduled job or contains structured checklist fields.
    pub protected: bool,
}

impl AssistantNoteRow {
    fn valid(&self, checked_at: Timestamp) -> bool {
        id_valid(&self.id)
            && self.revision > 0
            && self.updated_at <= checked_at
            && self
                .title
                .as_deref()
                .is_none_or(|text| text_valid(text, 256, false))
            && text_valid(&self.excerpt, 320, true)
            && (self.protected || (!self.archived && self.author == AssistantNoteAuthor::Owner))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantScheduleKind {
    Reminder,
    Research,
    SetupHealth,
    PersonaAnniversary,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantScheduleStatus {
    Scheduled,
    Paused,
    Cancelled,
    Finished,
    Expired,
    SourceChanged,
    Revoked,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantScheduleRow {
    pub id: String,
    pub revision: u64,
    pub kind: AssistantScheduleKind,
    pub status: AssistantScheduleStatus,
    pub next_due: Option<Timestamp>,
    pub expires_at: Timestamp,
    pub time_zone: String,
    pub runs: u16,
    pub last_run_at: Option<Timestamp>,
    /// None means no comparable conclusion. An unavailable source is not
    /// evidence of an unchanged page.
    pub last_change: Option<bool>,
}

impl AssistantScheduleRow {
    pub(super) fn valid(&self, checked_at: Timestamp, expires_at: Timestamp) -> bool {
        id_valid(&self.id)
            && self.revision > 0
            && self.expires_at <= expires_at
            && !self.time_zone.is_empty()
            && text_valid(&self.time_zone, 80, false)
            && self.next_due.is_none_or(|time| time < self.expires_at)
            && (self.runs > 0) == self.last_run_at.is_some()
            && self.last_run_at.is_none_or(|time| time <= checked_at)
            && (self.last_change.is_none() || self.runs > 0)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWorkbenchResult {
    Notes {
        rows: Vec<AssistantNoteRow>,
        next_offset: Option<u16>,
    },
    Note {
        note: AssistantNoteRow,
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
        rows: Vec<AssistantScheduleRow>,
        next_offset: Option<u16>,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkbenchReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantWorkbenchResult,
}

fn page(offset: u16, rows: usize, next: Option<u16>) -> bool {
    rows <= ASSISTANT_WORKBENCH_PAGE
        && usize::from(offset) + rows <= usize::from(MAX_OFFSET)
        && next.is_none_or(|value| {
            rows == ASSISTANT_WORKBENCH_PAGE
                && usize::from(value) == usize::from(offset) + rows
                && value < MAX_OFFSET
        })
}

impl AssistantWorkbenchReply {
    pub fn validate_for(
        &self,
        request: &AssistantWorkbenchRequest,
    ) -> Result<(), UiaProtocolError> {
        use AssistantWorkbenchAction as A;
        use AssistantWorkbenchResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.sharing_revision)
            || self.checked_at >= self.expires_at
            || (request.action.writes() && !self.writable)
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let mut ids = HashSet::new();
        let valid = match (&request.action, &self.result) {
            (
                A::List {
                    offset, archived, ..
                },
                R::Notes { rows, next_offset },
            ) => {
                page(*offset, rows.len(), *next_offset)
                    && rows.iter().all(|row| {
                        ids.insert(row.id.as_str())
                            && row.valid(self.checked_at)
                            && (*archived || !row.archived)
                    })
            }
            (A::Get { id }, R::Note { note, text }) => {
                &note.id == id
                    && note.valid(self.checked_at)
                    && !text.trim().is_empty()
                    && text_valid(text, ASSISTANT_NOTE_BYTES, true)
                    && text.starts_with(&note.excerpt)
            }
            (A::Scheduled { offset }, R::Scheduled { rows, next_offset }) => {
                page(*offset, rows.len(), *next_offset)
                    && rows.iter().all(|row| {
                        ids.insert(row.id.as_str()) && row.valid(self.checked_at, self.expires_at)
                    })
            }
            (A::Save { id, expected, .. } | A::Delete { id, expected }, result) => match result {
                R::Saved {
                    id: found,
                    revision,
                    current_revision,
                    replay,
                    deleted,
                } => {
                    found == id
                        && *revision == expected + 1
                        && current_revision >= revision
                        && (*replay || revision == current_revision)
                        && (revision != current_revision
                            || *deleted == matches!(&request.action, A::Delete { .. }))
                        && (!matches!(&request.action, A::Delete { .. }) || *deleted)
                }
                R::Conflict {
                    id: found,
                    current_revision,
                } => id == found && current_revision.is_none_or(|revision| revision > 0),
                R::Protected { id: found } => id == found,
                _ => false,
            },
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

    fn select(action: AssistantWorkbenchAction) -> TestResult<AssistantWorkbenchRequest> {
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
        request: &AssistantWorkbenchRequest,
        result: AssistantWorkbenchResult,
    ) -> TestResult<AssistantWorkbenchReply> {
        Ok(AssistantWorkbenchReply {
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

    #[test]
    fn notebook_rejects_opaque_action_injection_and_wrong_scope_receipts() -> TestResult {
        let request = select(AssistantWorkbenchAction::Save {
            id: "n".into(),
            expected: 2,
            text: "Approved\ntext".into(),
        })?;
        let answer = result(
            &request,
            AssistantWorkbenchResult::Saved {
                id: "n".into(),
                revision: 3,
                current_revision: 3,
                replay: false,
                deleted: false,
            },
        )?;
        answer.validate_for(&request)?;
        let mut stale = request.clone();
        stale.sharing_revision = None;
        assert!(stale.validate().is_err());
        stale.sharing_revision = Some(NonZeroU64::MIN);
        assert!(answer.validate_for(&stale).is_err());
        let mut wrong = answer.clone();
        wrong.writable = false;
        assert!(wrong.validate_for(&request).is_err());
        let mut wrong = answer.clone();
        wrong.grant_revision = NonZeroU64::MIN;
        assert!(wrong.validate_for(&request).is_err());
        let mut wrong = answer.clone();
        wrong.instance.key.scope.user_id = "other".into();
        assert!(wrong.validate_for(&request).is_err());
        for (field, value) in [
            ("actor", json!("owner")),
            ("tenant", json!("foreign")),
            ("trigger", json!("arbitrary")),
            ("raw_path", json!("/tmp/private")),
        ] {
            let mut injected = json!(request);
            injected["action"][field] = value;
            assert!(serde_json::from_value::<AssistantWorkbenchRequest>(injected).is_err());
        }
        let mut wrong = json!(answer);
        wrong["result"]["revision"] = json!(1);
        assert!(
            serde_json::from_value::<AssistantWorkbenchReply>(wrong)?
                .validate_for(&request)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn notebook_bounds_page_cursor_duplicate_rows_and_utf8_bytes() -> TestResult {
        let request = select(AssistantWorkbenchAction::List {
            query: String::new(),
            offset: 0,
            archived: false,
        })?;
        let mut rows = Vec::new();
        for index in 0..ASSISTANT_WORKBENCH_PAGE {
            rows.push(AssistantNoteRow {
                id: format!("n{index}"),
                revision: 1,
                title: None,
                excerpt: "ok".into(),
                author: AssistantNoteAuthor::Owner,
                updated_at: Timestamp::UNIX_EPOCH,
                archived: false,
                pinned: false,
                protected: false,
            });
        }
        let page = |rows, next_offset| {
            result(
                &request,
                AssistantWorkbenchResult::Notes { rows, next_offset },
            )
        };
        page(rows.clone(), Some(20))?.validate_for(&request)?;
        assert!(
            page(rows.clone(), Some(19))?
                .validate_for(&request)
                .is_err()
        );
        rows[1] = rows[0].clone();
        assert!(page(rows, None)?.validate_for(&request).is_err());
        for (id, text) in [
            ("..", "text".into()),
            ("a/b", "text".into()),
            ("ok", "text\u{202e}".into()),
            ("ok", "ä".repeat(ASSISTANT_NOTE_BYTES / 2 + 1)),
        ] {
            assert!(
                select(AssistantWorkbenchAction::Save {
                    id: id.into(),
                    expected: 0,
                    text
                })?
                .validate()
                .is_err()
            );
        }
        Ok(())
    }
}
