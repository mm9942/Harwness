//! Device-scoped administration of explicitly shared hosted facts.
//! No file, remote source, private-room selector or processor grant can be
//! created for these facts. Only an exact Get returns one approved text.
//!
//! The separately negotiated `Shared` variants manage spaces that several of
//! the owner's own assistants use. Only they can grant a named assistant
//! access, and only to such a shared space, never to a private fact.

use std::{collections::BTreeSet, num::NonZeroU64};

use harw_types::ContentDigest;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceId, AssistantInstanceRef, DefinitionRef, MAX_PROFILE_ASSISTANTS,
    UiaProtocolError, notebook2::digest_set,
};

pub const ASSISTANT_MEMORY_PAGE: usize = 16;
pub const ASSISTANT_MEMORY_BYTES: usize = 3 * 1024;
const MAX_OFFSET: usize = 256;
const MAX_SELECTION: usize = 8;
const MAX_SOURCES: usize = 32;
/// Shared spaces of one owner on one coordinator.
pub const ASSISTANT_SHARED_MEMORY_SPACES: usize = 32;
/// Live records in one shared space.
pub const ASSISTANT_SHARED_MEMORY_RECORDS: usize = 64;
/// Assistant grants on one shared space.
pub const ASSISTANT_SHARED_MEMORY_GRANTS: usize = 64;
const MAX_ROUTE_ID: usize = 128;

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
            // Not a device right on private facts. The host decides from its
            // own enrollment of this device.
            Shared { .. } => true,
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
    /// Memory shared between assistants. Needs its own negotiated feature.
    Shared {
        action: AssistantSharedMemoryAction,
    },
}

impl AssistantMemoryAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        match self {
            Self::Save { .. } | Self::Forget { .. } | Self::Select { .. } | Self::Revoke { .. } => {
                true
            }
            Self::Shared { action } => action.writes(),
            Self::Overview | Self::Search { .. } | Self::Get { .. } => false,
        }
    }

    /// Only for a peer that acknowledged `assistant.memory.spaces.v2` too.
    #[must_use]
    pub fn requires_spaces_v2(&self) -> bool {
        matches!(self, Self::Shared { .. })
    }
}

/// Neither right implies the other, and neither gives any work right.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantSharedMemoryRight {
    Read,
    Write,
}

/// `Lessons` is a separate write right. Reading is always for conversation.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantSharedMemoryPurpose {
    Conversation,
    Lessons,
}

/// What a stored grant is worth now. Only `Active` admits a recall or write.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantSharedMemoryState {
    Active,
    Expired,
    Paused,
    /// The assistant is released, retired, missing or another one by now.
    Unavailable,
    /// The assistant no longer uses the approved model route.
    ModelChanged,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantSharedMemoryAction {
    Spaces,
    Space {
        space: String,
    },
    Get {
        space: String,
        fact: String,
    },
    Create {
        space: String,
    },
    /// Exact recipient and records of a grant, without any effect.
    Preview {
        space: String,
        instance: AssistantInstanceId,
        right: AssistantSharedMemoryRight,
        purpose: AssistantSharedMemoryPurpose,
        /// None lasts until the owner revokes it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<Timestamp>,
    },
    Grant {
        space: String,
        instance: AssistantInstanceId,
        right: AssistantSharedMemoryRight,
        purpose: AssistantSharedMemoryPurpose,
        /// None lasts until the owner revokes it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<Timestamp>,
        /// From the preview of exactly these fields.
        proof: ContentDigest,
    },
    Revoke {
        space: String,
        instance: AssistantInstanceId,
        right: AssistantSharedMemoryRight,
        purpose: AssistantSharedMemoryPurpose,
        /// Revision of this grant.
        expected: u64,
    },
    /// The author is the assistant of the request, for conversation.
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
}

impl AssistantSharedMemoryAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        match self {
            Self::Create { .. }
            | Self::Grant { .. }
            | Self::Revoke { .. }
            | Self::Save { .. }
            | Self::Forget { .. } => true,
            Self::Spaces | Self::Space { .. } | Self::Get { .. } | Self::Preview { .. } => false,
        }
    }

    fn valid(&self, sharing: Option<NonZeroU64>) -> bool {
        if matches!(self, Self::Spaces) {
            return true;
        }
        sharing.is_some()
            && match self {
                Self::Spaces => true,
                Self::Space { space } | Self::Create { space } => name(space),
                Self::Get { space, fact } => name(space) && name(fact),
                Self::Preview {
                    space,
                    right,
                    purpose,
                    ..
                } => name(space) && right.admits(*purpose),
                Self::Grant {
                    space,
                    right,
                    purpose,
                    proof,
                    ..
                } => name(space) && right.admits(*purpose) && digest_set(proof),
                Self::Revoke {
                    space,
                    right,
                    purpose,
                    expected,
                    ..
                } => name(space) && right.admits(*purpose) && (1..u64::MAX).contains(expected),
                Self::Save {
                    space,
                    fact,
                    expected,
                    text,
                } => name(space) && name(fact) && *expected != u64::MAX && body(text),
                Self::Forget {
                    space,
                    fact,
                    expected,
                } => name(space) && name(fact) && (1..u64::MAX).contains(expected),
            }
    }
}

impl AssistantSharedMemoryRight {
    fn admits(self, purpose: AssistantSharedMemoryPurpose) -> bool {
        self == Self::Write || purpose == AssistantSharedMemoryPurpose::Conversation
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
            Shared { action } => action.valid(sharing),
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
    /// Shared writes answer with `Changed` or `Conflict` instead.
    Shared {
        result: AssistantSharedMemoryResult,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSharedMemorySpace {
    pub space: String,
    pub records: u32,
    /// Active read grants only.
    pub readers: u32,
    /// Active write grants only.
    pub writers: u32,
}

impl AssistantSharedMemorySpace {
    fn valid(&self) -> bool {
        name(&self.space)
            && self.records as usize <= ASSISTANT_SHARED_MEMORY_RECORDS
            && self.readers.saturating_add(self.writers) as usize <= ASSISTANT_SHARED_MEMORY_GRANTS
    }
}

/// One of the owner's assistants on this coordinator, as a possible recipient.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSharedMemoryAssistant {
    pub instance: AssistantInstanceId,
    pub active: bool,
    /// Route that a read grant would name. None if none is confirmed now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSharedMemoryGrant {
    pub instance: AssistantInstanceId,
    pub right: AssistantSharedMemoryRight,
    pub purpose: AssistantSharedMemoryPurpose,
    pub revision: u64,
    /// None lasts until the owner revokes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    pub state: AssistantSharedMemoryState,
    /// Approved route of a read grant. A write grant names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl AssistantSharedMemoryGrant {
    fn valid(&self, checked_at: Timestamp) -> bool {
        use AssistantSharedMemoryState as State;
        self.right.admits(self.purpose)
            && self.revision != 0
            && route(self.right, self.provider.as_deref(), self.model.as_deref())
            && match self.state {
                State::Active => self.expires_at.is_none_or(|end| end > checked_at),
                State::ModelChanged => self.right == AssistantSharedMemoryRight::Read,
                State::Expired => self.expires_at.is_some_and(|end| end <= checked_at),
                State::Paused | State::Unavailable => true,
            }
    }
}

/// Metadata with attribution. Only an exact Get returns the text.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSharedMemoryRecord {
    pub fact: String,
    pub revision: u64,
    pub updated: Timestamp,
    pub author: AssistantInstanceId,
    pub purpose: AssistantSharedMemoryPurpose,
    pub digest: ContentDigest,
}

impl AssistantSharedMemoryRecord {
    fn valid(&self, checked_at: Timestamp) -> bool {
        name(&self.fact)
            && self.revision != 0
            && self.updated <= checked_at
            && digest_set(&self.digest)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantSharedMemoryResult {
    Spaces {
        /// Zero as long as no shared space was ever created.
        revision: u64,
        rows: Vec<AssistantSharedMemorySpace>,
        assistants: Vec<AssistantSharedMemoryAssistant>,
    },
    Space {
        space: AssistantSharedMemorySpace,
        grants: Vec<AssistantSharedMemoryGrant>,
        records: Vec<AssistantSharedMemoryRecord>,
    },
    Record {
        space: String,
        record: AssistantSharedMemoryRecord,
        text: String,
    },
    Preview {
        space: String,
        instance: AssistantInstanceId,
        right: AssistantSharedMemoryRight,
        purpose: AssistantSharedMemoryPurpose,
        /// None lasts until the owner revokes it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<Timestamp>,
        /// Processor that would read the records. A write grant names none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Records the space holds now. A read grant also covers later ones.
        records: Vec<AssistantSharedMemoryRecord>,
        /// Revision of the grant that this one would replace.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current_revision: Option<u64>,
        proof: ContentDigest,
    },
}

fn route_id(value: &str) -> bool {
    !value.trim().is_empty() && text_safe(value, MAX_ROUTE_ID, false)
}

/// A read right names its exact processor, a write right has none.
fn route(right: AssistantSharedMemoryRight, provider: Option<&str>, model: Option<&str>) -> bool {
    match right {
        AssistantSharedMemoryRight::Read => {
            provider.is_some_and(route_id) && model.is_some_and(route_id)
        }
        AssistantSharedMemoryRight::Write => provider.is_none() && model.is_none(),
    }
}

fn shared_records(rows: &[AssistantSharedMemoryRecord], now: Timestamp) -> bool {
    let mut facts = BTreeSet::new();
    rows.len() <= ASSISTANT_SHARED_MEMORY_RECORDS
        && rows
            .iter()
            .all(|row| row.valid(now) && facts.insert(row.fact.as_str()))
}

impl AssistantSharedMemoryResult {
    fn valid(&self, action: &AssistantSharedMemoryAction, now: Timestamp) -> bool {
        use AssistantSharedMemoryAction as A;
        use AssistantSharedMemoryResult as R;
        match (action, self) {
            (
                A::Spaces,
                R::Spaces {
                    revision,
                    rows,
                    assistants,
                },
            ) => {
                let mut spaces = BTreeSet::new();
                let mut ids = BTreeSet::new();
                rows.len() <= ASSISTANT_SHARED_MEMORY_SPACES
                    && assistants.len() <= MAX_PROFILE_ASSISTANTS
                    && (*revision != 0 || rows.is_empty())
                    && rows
                        .iter()
                        .all(|row| row.valid() && spaces.insert(row.space.as_str()))
                    && assistants.iter().all(|row| {
                        row.provider.as_deref().is_none_or(route_id)
                            && row.model.as_deref().is_none_or(route_id)
                            && ids.insert(row.instance.as_str())
                    })
            }
            (
                A::Space { space: requested },
                R::Space {
                    space,
                    grants,
                    records,
                },
            ) => {
                let mut keys = BTreeSet::new();
                space.valid()
                    && &space.space == requested
                    && grants.len() <= ASSISTANT_SHARED_MEMORY_GRANTS
                    && grants.iter().all(|row| {
                        row.valid(now)
                            && keys.insert((row.instance.as_str(), row.right, row.purpose))
                    })
                    && shared_records(records, now)
            }
            (
                A::Get { space, fact },
                R::Record {
                    space: source,
                    record,
                    text,
                },
            ) => source == space && &record.fact == fact && record.valid(now) && body(text),
            (
                A::Preview {
                    space,
                    instance,
                    right,
                    purpose,
                    expires_at,
                },
                R::Preview {
                    space: source,
                    instance: recipient,
                    right: granted,
                    purpose: used,
                    expires_at: end,
                    provider,
                    model,
                    records,
                    current_revision,
                    proof,
                },
            ) => {
                source == space
                    && recipient == instance
                    && granted == right
                    && used == purpose
                    && end == expires_at
                    && route(*right, provider.as_deref(), model.as_deref())
                    && shared_records(records, now)
                    && *current_revision != Some(0)
                    && digest_set(proof)
            }
            _ => false,
        }
    }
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
            // `writable` describes the private facts of this device only.
            || request.action.writes()
                && !self.writable
                && !request.action.requires_spaces_v2()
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
            (A::Shared { action }, R::Changed { revision, .. }) => match action {
                AssistantSharedMemoryAction::Save { expected, .. }
                | AssistantSharedMemoryAction::Forget { expected, .. } => {
                    expected.checked_add(1) == Some(*revision)
                }
                action => action.writes() && *revision != 0,
            },
            (A::Shared { action }, R::Shared { result }) => result.valid(action, now),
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

    type TestResult = Result<(), Box<dyn std::error::Error>>;
    type Shared = AssistantSharedMemoryAction;
    type SharedView = AssistantSharedMemoryResult;

    fn instance(name: &str) -> Result<AssistantInstanceId, UiaProtocolError> {
        AssistantInstanceId::parse(name)
    }

    fn shared(action: Shared) -> AssistantMemoryAction {
        AssistantMemoryAction::Shared { action }
    }

    fn preview(right: AssistantSharedMemoryRight) -> Result<Shared, UiaProtocolError> {
        Ok(Shared::Preview {
            space: "house".into(),
            instance: instance("research")?,
            right,
            purpose: AssistantSharedMemoryPurpose::Conversation,
            expires_at: None,
        })
    }

    fn shared_record(now: Timestamp) -> Result<AssistantSharedMemoryRecord, UiaProtocolError> {
        Ok(AssistantSharedMemoryRecord {
            fact: "heating".into(),
            revision: 2,
            updated: now,
            author: instance("personal")?,
            purpose: AssistantSharedMemoryPurpose::Conversation,
            digest: ContentDigest::of(b"heating"),
        })
    }

    fn shared_grant(right: AssistantSharedMemoryRight) -> TestValue<AssistantSharedMemoryGrant> {
        let read = right == AssistantSharedMemoryRight::Read;
        Ok(AssistantSharedMemoryGrant {
            instance: instance("research")?,
            right,
            purpose: AssistantSharedMemoryPurpose::Conversation,
            revision: 4,
            expires_at: None,
            state: AssistantSharedMemoryState::Active,
            provider: read.then(|| "local".into()),
            model: read.then(|| "small".into()),
        })
    }

    type TestValue<T> = Result<T, UiaProtocolError>;

    fn previewed(now: Timestamp, right: AssistantSharedMemoryRight) -> TestValue<SharedView> {
        let read = right == AssistantSharedMemoryRight::Read;
        Ok(SharedView::Preview {
            space: "house".into(),
            instance: instance("research")?,
            right,
            purpose: AssistantSharedMemoryPurpose::Conversation,
            expires_at: None,
            provider: read.then(|| "local".into()),
            model: read.then(|| "small".into()),
            records: vec![shared_record(now)?],
            current_revision: None,
            proof: ContentDigest::of(b"proof"),
        })
    }

    #[test]
    fn private_actions_and_replies_keep_their_first_version_bytes() -> TestResult {
        for (action, expected) in [
            (AssistantMemoryAction::Overview, r#"{"kind":"overview"}"#),
            (
                AssistantMemoryAction::Get {
                    space: "ideas".into(),
                    fact: "painting".into(),
                },
                r#"{"kind":"get","space":"ideas","fact":"painting"}"#,
            ),
            (
                AssistantMemoryAction::Revoke {
                    space: "ideas".into(),
                    fact: "painting".into(),
                    expected: 3,
                    right: AssistantMemoryRight::Inference,
                },
                r#"{"kind":"revoke","space":"ideas","fact":"painting","expected":3,"right":"inference"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&action)?, expected);
            assert!(!action.requires_spaces_v2());
        }
        assert_eq!(
            serde_json::to_string(&AssistantMemoryResult::Changed {
                revision: 4,
                replay: false,
            })?,
            r#"{"kind":"changed","revision":4,"replay":false}"#
        );
        assert_eq!(
            serde_json::to_string(&AssistantMemoryAccess {
                view: true,
                ..Default::default()
            })?,
            r#"{"view":true,"save":false,"forget":false,"select":false,"revoke":false}"#
        );
        Ok(())
    }

    #[test]
    fn every_shared_variant_round_trips_and_is_separately_marked() -> TestResult {
        let now = Timestamp::now();
        let (space, fact) = (String::from("house"), String::from("heating"));
        let read = AssistantSharedMemoryRight::Read;
        let purpose = AssistantSharedMemoryPurpose::Conversation;
        let actions = [
            (Shared::Spaces, false),
            (
                Shared::Space {
                    space: space.clone(),
                },
                false,
            ),
            (
                Shared::Get {
                    space: space.clone(),
                    fact: fact.clone(),
                },
                false,
            ),
            (preview(read)?, false),
            (
                Shared::Create {
                    space: space.clone(),
                },
                true,
            ),
            (
                Shared::Grant {
                    space: space.clone(),
                    instance: instance("research")?,
                    right: read,
                    purpose,
                    expires_at: Some(now),
                    proof: ContentDigest::of(b"proof"),
                },
                true,
            ),
            (
                Shared::Revoke {
                    space: space.clone(),
                    instance: instance("research")?,
                    right: read,
                    purpose,
                    expected: 4,
                },
                true,
            ),
            (
                Shared::Save {
                    space: space.clone(),
                    fact: fact.clone(),
                    expected: 0,
                    text: "Off in May".into(),
                },
                true,
            ),
            (
                Shared::Forget {
                    space: space.clone(),
                    fact,
                    expected: 2,
                },
                true,
            ),
        ];
        for (action, writes) in actions {
            let spaces = action == Shared::Spaces;
            let action = shared(action);
            assert!(action.requires_spaces_v2());
            assert_eq!(action.writes(), writes);
            assert!(AssistantMemoryAccess::default().admits(&action));
            assert!(action.validate(NonZeroU64::new(1)).is_ok());
            assert_eq!(action.validate(None).is_ok(), spaces);
            let encoded = serde_json::to_string(&action)?;
            assert!(serde_json::from_str::<AssistantMemoryAction>(&encoded)? == action);
        }
        let row = AssistantSharedMemorySpace {
            space: space.clone(),
            records: 1,
            readers: 1,
            writers: 0,
        };
        for result in [
            SharedView::Spaces {
                revision: 1,
                rows: vec![row.clone()],
                assistants: vec![AssistantSharedMemoryAssistant {
                    instance: instance("research")?,
                    active: true,
                    provider: None,
                    model: None,
                }],
            },
            SharedView::Space {
                space: row,
                grants: vec![shared_grant(read)?],
                records: vec![shared_record(now)?],
            },
            SharedView::Record {
                space,
                record: shared_record(now)?,
                text: "Off in May".into(),
            },
            previewed(now, read)?,
        ] {
            let result = AssistantMemoryResult::Shared { result };
            let encoded = serde_json::to_string(&result)?;
            assert!(serde_json::from_str::<AssistantMemoryResult>(&encoded)? == result);
        }
        Ok(())
    }

    #[test]
    fn a_shared_grant_until_revoked_names_no_end_and_reading_has_one_purpose() -> TestResult {
        let read = AssistantSharedMemoryRight::Read;
        let encoded = serde_json::to_string(&preview(read)?)?;
        assert!(!encoded.contains("expires_at"));
        assert!(!serde_json::to_string(&shared_grant(read)?)?.contains("expires_at"));
        for (right, valid) in [(read, false), (AssistantSharedMemoryRight::Write, true)] {
            let action = shared(Shared::Preview {
                space: "house".into(),
                instance: instance("research")?,
                right,
                purpose: AssistantSharedMemoryPurpose::Lessons,
                expires_at: None,
            });
            assert_eq!(action.validate(NonZeroU64::new(1)).is_ok(), valid);
        }
        Ok(())
    }

    #[test]
    fn a_shared_reply_belongs_to_the_exact_space_record_and_recipient() -> TestResult {
        let now = Timestamp::now();
        let read = AssistantSharedMemoryRight::Read;
        let write = AssistantSharedMemoryRight::Write;
        let valid = |result: SharedView, action: Shared| {
            AssistantMemoryResult::Shared { result }
                .validate(&shared(action), now)
                .is_ok()
        };
        let get = |space: &str, fact: &str| Shared::Get {
            space: space.into(),
            fact: fact.into(),
        };
        let record = |text: &str| -> TestValue<SharedView> {
            Ok(SharedView::Record {
                space: "house".into(),
                record: shared_record(now)?,
                text: text.into(),
            })
        };
        assert!(valid(record("Off in May")?, get("house", "heating")));
        assert!(!valid(record("Off in May")?, get("garden", "heating")));
        assert!(!valid(record("Off in May")?, get("house", "windows")));
        assert!(!valid(record(" ")?, get("house", "heating")));

        assert!(valid(previewed(now, read)?, preview(read)?));
        assert!(valid(previewed(now, write)?, preview(write)?));
        assert!(!valid(previewed(now, read)?, preview(write)?));
        let mut other = preview(read)?;
        if let Shared::Preview { instance: id, .. } = &mut other {
            *id = instance("personal")?;
        }
        assert!(!valid(previewed(now, read)?, other));
        let mut unnamed = previewed(now, read)?;
        if let SharedView::Preview { model, .. } = &mut unnamed {
            *model = None;
        }
        assert!(!valid(unnamed, preview(read)?));

        // Private and shared results never answer for each other.
        let private = AssistantMemoryAction::Get {
            space: "house".into(),
            fact: "heating".into(),
        };
        let result = AssistantMemoryResult::Shared {
            result: record("Off in May")?,
        };
        assert!(result.validate(&private, now).is_err());
        let changed = |revision| AssistantMemoryResult::Changed {
            revision,
            replay: false,
        };
        let save = shared(Shared::Save {
            space: "house".into(),
            fact: "heating".into(),
            expected: 2,
            text: "Off in June".into(),
        });
        assert!(changed(3).validate(&save, now).is_ok());
        assert!(changed(4).validate(&save, now).is_err());
        assert!(changed(1).validate(&shared(Shared::Spaces), now).is_err());
        Ok(())
    }

    #[test]
    fn shared_lists_are_bounded_unique_and_dated() -> TestResult {
        let now = Timestamp::now();
        let read = AssistantSharedMemoryRight::Read;
        let request = Shared::Space {
            space: "house".into(),
        };
        let valid = |grants, records| {
            SharedView::Space {
                space: AssistantSharedMemorySpace {
                    space: "house".into(),
                    records: 1,
                    readers: 1,
                    writers: 0,
                },
                grants,
                records,
            }
            .valid(&request, now)
        };
        let (grant, record) = (shared_grant(read)?, shared_record(now)?);
        assert!(valid(vec![grant.clone()], vec![record.clone()]));
        assert!(!valid(vec![grant.clone(), grant.clone()], vec![]));
        assert!(!valid(vec![], vec![record.clone(), record.clone()]));
        let mut late = record.clone();
        late.updated = now.checked_add(jiff::SignedDuration::from_secs(1))?;
        assert!(!valid(vec![], vec![late]));
        let mut ended = grant.clone();
        ended.expires_at = Some(now);
        assert!(!valid(vec![ended.clone()], vec![]));
        ended.state = AssistantSharedMemoryState::Expired;
        assert!(valid(vec![ended], vec![]));
        let many = |count: usize| {
            (0..count)
                .map(|index| AssistantSharedMemoryRecord {
                    fact: format!("fact-{index}"),
                    ..record.clone()
                })
                .collect::<Vec<_>>()
        };
        assert!(valid(vec![], many(ASSISTANT_SHARED_MEMORY_RECORDS)));
        assert!(!valid(vec![], many(ASSISTANT_SHARED_MEMORY_RECORDS + 1)));
        let empty = |revision, rows| {
            SharedView::Spaces {
                revision,
                rows,
                assistants: vec![],
            }
            .valid(&Shared::Spaces, now)
        };
        assert!(empty(0, vec![]));
        assert!(!empty(
            0,
            vec![AssistantSharedMemorySpace {
                space: "house".into(),
                records: 0,
                readers: 0,
                writers: 0,
            }]
        ));
        Ok(())
    }
}
