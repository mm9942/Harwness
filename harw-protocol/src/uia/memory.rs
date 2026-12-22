//! Device-scoped administration of explicitly shared hosted facts.
//! No file, remote source, private-room selector or processor grant can be
//! created over this channel. Only an exact Get returns one approved text.

use std::{collections::BTreeSet, num::NonZeroU64};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{AssistantInstanceRef, DefinitionRef, UiaProtocolError};

pub const ASSISTANT_MEMORY_PAGE: usize = 16;
pub const ASSISTANT_MEMORY_BYTES: usize = 3 * 1024;
const MAX_OFFSET: usize = 256;
const MAX_SELECTION: usize = 8;
const MAX_SOURCES: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantMemoryRight {
    Read,
    Inference,
    Outreach,
}

#[derive(Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryAccess {
    pub view: bool,
    pub save: bool,
    pub forget: bool,
    pub select: bool,
    pub revoke: bool,
}

impl AssistantMemoryAccess {
    #[must_use]
    pub fn writable(self) -> bool {
        self.save || self.forget || self.select || self.revoke
    }

    #[must_use]
    pub fn admits(self, action: &AssistantMemoryAction) -> bool {
        use AssistantMemoryAction::*;
        match action {
            Overview | Search { .. } => true,
            Get { .. } => self.view,
            Save { .. } => self.save,
            Forget { .. } => self.forget,
            Select { .. } => self.select,
            Revoke { .. } => self.revoke,
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantMemoryAction {
    Overview,
    Search {
        query: String,
        offset: u16,
    },
    Get {
        space: String,
        fact: String,
    },
    Save {
        space: String,
        fact: String,
        expected: u64,
        text: String,
    },
    Forget {
        space: String,
        fact: String,
        expected: u64,
    },
    Select {
        expected: u64,
        read: Vec<String>,
        write: Option<String>,
    },
    Revoke {
        space: String,
        fact: String,
        expected: u64,
        right: AssistantMemoryRight,
    },
}

impl AssistantMemoryAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(
            self,
            Self::Save { .. } | Self::Forget { .. } | Self::Select { .. } | Self::Revoke { .. }
        )
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantMemoryAction,
}

fn name(label: &str) -> bool {
    (1..=60).contains(&label.len())
        && !label.starts_with('-')
        && label
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn text_safe(text: &str, max: usize, multiline: bool) -> bool {
    text.len() <= max && !text.chars().any(|ch| {
        (ch.is_control() && !(multiline && matches!(ch, '\n' | '\t')))
            || matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}')
    })
}

fn selection(read: &[String], write: Option<&str>) -> bool {
    read.len() <= MAX_SELECTION
        && read.iter().all(|s| name(s))
        && read.iter().collect::<BTreeSet<_>>().len() == read.len()
        && write.is_none_or(name)
}

fn body(text: &str) -> bool {
    !text.trim().is_empty() && text_safe(text, ASSISTANT_MEMORY_BYTES, true)
}

impl AssistantMemoryRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        self.definition.validate()?;
        self.action.validate(self.sharing_revision)
    }
}

impl AssistantMemoryAction {
    fn validate(&self, sharing: Option<NonZeroU64>) -> Result<(), UiaProtocolError> {
        use AssistantMemoryAction::*;
        let valid = match self {
            Overview => true,
            Search { query, offset } => {
                text_safe(query, 256, false)
                    && usize::from(*offset) < MAX_OFFSET
                    && (*offset == 0 || sharing.is_some())
            }
            Get { space, fact } => sharing.is_some() && name(space) && name(fact),
            Save {
                space,
                fact,
                expected,
                text,
            } => {
                sharing.is_some()
                    && name(space)
                    && name(fact)
                    && *expected != u64::MAX
                    && body(text)
            }
            Forget {
                space,
                fact,
                expected,
            }
            | Revoke {
                space,
                fact,
                expected,
                ..
            } => sharing.is_some() && name(space) && name(fact) && (1..u64::MAX).contains(expected),
            Select {
                expected,
                read,
                write,
            } => sharing.is_some() && *expected != u64::MAX && selection(read, write.as_deref()),
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemorySource {
    pub space: String,
    pub shared: bool,
    /// Only separately approved fact projections. No project file access.
    pub project: bool,
    pub online: bool,
    pub writable: bool,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryRow {
    pub space: String,
    pub fact: String,
    /// This row is an exact, read-only project projection.
    pub project: bool,
    pub revision: u64,
    pub updated: Timestamp,
    pub can_save: bool,
    pub read_revision: u64,
    pub inference_revision: Option<u64>,
    pub outreach_revision: Option<u64>,
    pub inference: bool,
    pub outreach: bool,
}

impl AssistantMemoryRow {
    fn valid(&self, checked_at: Timestamp) -> bool {
        name(&self.space)
            && name(&self.fact)
            && !(self.project && (self.can_save || self.inference || self.outreach))
            && self.revision != 0
            && self.updated <= checked_at
            && self.read_revision != 0
            && self.inference == self.inference_revision.is_some()
            && self.outreach == self.outreach_revision.is_some()
            && self
                .inference_revision
                .is_none_or(|revision| revision > self.read_revision)
            && self
                .outreach_revision
                .is_none_or(|revision| revision > self.read_revision)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantMemoryResult {
    Overview {
        sources: Vec<AssistantMemorySource>,
        can_select: bool,
        revision: u64,
        read: Vec<String>,
        write: Option<String>,
    },
    Records {
        rows: Vec<AssistantMemoryRow>,
        next_offset: Option<u16>,
    },
    Record {
        row: AssistantMemoryRow,
        text: String,
    },
    Changed {
        revision: u64,
        replay: bool,
    },
    Conflict {
        current_revision: Option<u64>,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub access: AssistantMemoryAccess,
    pub writable: bool,
    /// Some approved sources were unavailable during this overview or search.
    pub partial: bool,
    pub result: AssistantMemoryResult,
}

impl AssistantMemoryReply {
    pub fn validate_for(&self, request: &AssistantMemoryRequest) -> Result<(), UiaProtocolError> {
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || self.writable != self.access.writable()
            || !self.access.admits(&request.action)
            || request
                .sharing_revision
                .is_some_and(|revision| self.sharing_revision != revision)
            || self.checked_at >= self.expires_at
            || self.partial
                && !matches!(
                    &request.action,
                    AssistantMemoryAction::Overview | AssistantMemoryAction::Search { .. }
                )
            || request.action.writes() && !self.writable
            || match &self.result {
                AssistantMemoryResult::Overview {
                    can_select,
                    sources,
                    ..
                } => {
                    *can_select && !self.access.select
                        || !self.access.view && sources.iter().any(|source| source.project)
                        || self.writable && sources.iter().all(|source| source.project)
                }
                AssistantMemoryResult::Records { rows, .. } => rows.iter().any(|row| {
                    row.can_save && !self.access.save || row.project && !self.access.view
                }),
                AssistantMemoryResult::Record { row, .. } => row.can_save && !self.access.save,
                _ => false,
            }
        {
            return Err(UiaProtocolError::Capabilities);
        }
        self.result.validate(&request.action, self.checked_at)
    }
}

impl AssistantMemoryResult {
    fn validate(
        &self,
        action: &AssistantMemoryAction,
        now: Timestamp,
    ) -> Result<(), UiaProtocolError> {
        use AssistantMemoryAction as A;
        use AssistantMemoryResult as R;
        let valid = match (action, self) {
            (
                A::Overview,
                R::Overview {
                    sources,
                    can_select,
                    revision,
                    read,
                    write,
                },
            ) => {
                let mut ids = BTreeSet::new();
                !sources.is_empty()
                    && sources.len() <= MAX_SOURCES
                    && sources.iter().all(|row| {
                        name(&row.space)
                            && (row.online || !row.writable)
                            && (!row.project
                                || (row.online
                                    && !row.shared
                                    && !row.writable
                                    && !*can_select
                                    && read.contains(&row.space)
                                    && write.as_ref() != Some(&row.space)))
                            && ids.insert(&row.space)
                    })
                    && selection(read, write.as_deref())
                    && read.iter().all(|space| ids.contains(space))
                    && write.as_ref().is_none_or(|space| ids.contains(space))
                    && (*revision != 0 || read.is_empty() && write.is_none())
            }
            (A::Search { offset, .. }, R::Records { rows, next_offset }) => {
                let mut ids = BTreeSet::new();
                let next = usize::from(*offset).saturating_add(rows.len());
                rows.len() <= ASSISTANT_MEMORY_PAGE
                    && next <= MAX_OFFSET
                    && rows
                        .iter()
                        .all(|row| row.valid(now) && ids.insert((&row.space, &row.fact)))
                    && next_offset.is_none_or(|cursor| {
                        rows.len() == ASSISTANT_MEMORY_PAGE
                            && usize::from(cursor) == next
                            && next < MAX_OFFSET
                    })
            }
            (A::Get { space, fact }, R::Record { row, text }) => {
                row.valid(now) && &row.space == space && &row.fact == fact && body(text)
            }
            (
                A::Save { expected, .. } | A::Forget { expected, .. } | A::Select { expected, .. },
                R::Changed { revision, .. },
            ) => expected.checked_add(1) == Some(*revision),
            (A::Revoke { .. }, R::Changed { revision, .. }) => *revision != 0,
            (action, R::Conflict { current_revision }) => {
                action.writes() && *current_revision != Some(0)
            }
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_text_and_writes_need_sharing_and_no_transport_or_processor_selector() {
        let save = AssistantMemoryAction::Save {
            space: "ideas".into(),
            fact: "painting".into(),
            expected: 0,
            text: "Blue".into(),
        };
        assert!(save.validate(None).is_err());
        assert!(save.validate(NonZeroU64::new(1)).is_ok());
        let invalid = AssistantMemoryAction::Select {
            expected: 1,
            read: vec!["ideas".into(), "ideas".into()],
            write: None,
        };
        assert!(invalid.validate(NonZeroU64::new(1)).is_err());
        assert!(
            serde_json::from_str::<AssistantMemoryAction>(
                r#"{"kind":"get","space":"ideas","fact":"painting","path":"/tmp/source"}"#,
            )
            .is_err()
        );
        for selector in ["../other", "private:other", "MixedCase", "hidden\u{202e}"] {
            let action = AssistantMemoryAction::Get {
                space: selector.into(),
                fact: "painting".into(),
            };
            assert!(action.validate(NonZeroU64::new(1)).is_err());
        }
    }

    #[test]
    fn a_search_never_returns_fact_text_or_a_foreign_cursor() {
        let now = Timestamp::now();
        let action = AssistantMemoryAction::Search {
            query: String::new(),
            offset: 0,
        };
        let row = AssistantMemoryRow {
            space: "personal".into(),
            fact: "paint".into(),
            project: false,
            revision: 1,
            updated: now,
            can_save: false,
            read_revision: 1,
            inference_revision: None,
            outreach_revision: None,
            inference: false,
            outreach: false,
        };
        let item = AssistantMemoryResult::Record {
            row: row.clone(),
            text: "restricted".into(),
        };
        let mut project = row.clone();
        project.project = true;
        assert!(project.valid(now));
        project.can_save = true;
        assert!(!project.valid(now));
        project.can_save = false;
        project.inference = true;
        project.inference_revision = Some(2);
        assert!(!project.valid(now));
        assert!(item.validate(&action, now).is_err());
        let get = AssistantMemoryAction::Get {
            space: "other".into(),
            fact: "paint".into(),
        };
        assert!(item.validate(&get, now).is_err());
        let page = AssistantMemoryResult::Records {
            rows: vec![row],
            next_offset: Some(20),
        };
        assert!(page.validate(&action, now).is_err());
    }

    #[test]
    fn projected_sources_are_selected_locally_and_read_only() {
        let valid = |can_select, writable, write| {
            AssistantMemoryResult::Overview {
                sources: vec![AssistantMemorySource {
                    space: "repo".into(),
                    project: true,
                    shared: false,
                    online: true,
                    writable,
                }],
                can_select,
                revision: 1,
                read: vec!["repo".into()],
                write,
            }
            .validate(&AssistantMemoryAction::Overview, Timestamp::now())
            .is_ok()
        };
        assert!(valid(false, false, None));
        assert!(!valid(true, false, None));
        assert!(!valid(false, true, None));
        assert!(!valid(false, false, Some("repo".into())));
    }
}
