//! Optional feature project_memory_v1: project creation and memory settings.
//!
//! The client offers the feature on the regular Session carrier at minor 5.
//! The host may grant it only to an owner connection with observe and steer
//! and without an agent identity. No request carries a path, a principal or a
//! tenant. IDs are host-issued selections and never evidence of a right.
//! Without the feature the host omits isolated projects and denies them.
//!
//! `get` and `sources` are reads. Every change compares and sets `revision`.
//! Widening access, relink and delete need owner confirmation: the host
//! answers with a challenge, and only a confirmed repeat of the same request
//! takes effect. After an uncertain result the client reads again instead of
//! repeating the change.
//!
//! An absent optional field in a reply means unknown, never off or zero.

use std::{collections::HashSet, fmt, num::NonZeroU64};

use harw_types::SessionId;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    PortError,
    session_wire::{
        HelloAck, MAX_CLIENT_MSG_ID_BYTES, SESSION_WIRE_MINOR, features::PROJECT_MEMORY_V1,
    },
    uia::{AssistantInstanceId, is_safe_display_name},
};

pub const PROJECT_MEMORY_WIRE_MINOR: u32 = 5;
/// Isolated projects per home, and so the most rows of one sources reply.
pub const MAX_ISOLATED_PROJECTS: usize = 64;
/// Released projects one project may select.
pub const MAX_SELECTED_SOURCES: usize = 16;

const MAX_LABEL_BYTES: usize = 256;

/// Check the peer's acknowledgement in addition to the local opt-in.
#[must_use]
pub fn negotiated(ack: &HelloAck) -> bool {
    ack.host_epoch != 0
        && (PROJECT_MEMORY_WIRE_MINOR..=SESSION_WIRE_MINOR).contains(&ack.wire_minor)
        && ack.granted.observe
        && ack.granted.steer
        && ack
            .features
            .iter()
            .filter(|name| name.as_str() == PROJECT_MEMORY_V1)
            .count()
            == 1
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// Project keys and labels: bounded, non-empty and without control characters.
fn label(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_LABEL_BYTES && !value.chars().any(char::is_control)
}

fn bad_request() -> PortError {
    PortError::Protocol("invalid project memory request".into())
}

fn bad_reply() -> PortError {
    PortError::Protocol("invalid project memory response".into())
}

// Debug hides the value, because rows with these IDs derive Debug.
macro_rules! hex_id {
    ($(#[$doc:meta])* $name:ident, $len:literal, $error:literal) => {
        $(#[$doc])*
        #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String")]
        pub struct $name(String);

        impl $name {
            pub fn parse(value: &str) -> Result<Self, PortError> {
                Self::try_from(value.to_owned())
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = PortError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                if !hex(&value, $len) {
                    return Err(PortError::Protocol($error.into()));
                }
                Ok(Self(value))
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "(..)"))
            }
        }
    };
}

hex_id!(
    /// Stable project identity, independent of its folder.
    ProjectId,
    32,
    "invalid project ID"
);
hex_id!(
    /// The isolated memory part of one (UIA, project) pair.
    PartId,
    64,
    "invalid project part ID"
);
hex_id!(
    /// Host-issued token of one [`ProjectMemoryChallenge`].
    ProjectConfirmation,
    64,
    "invalid project confirmation"
);

/// Memory state of a project as the host verified it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectMemoryState {
    /// Normal memory, no part of its own.
    Ordinary,
    /// Own isolated part.
    Isolated,
    /// The folder no longer matches the project. The owner must decide.
    Locked,
    Deleting,
    Deleted,
    /// Not verifiable right now. Never a reason to use normal memory.
    Unavailable,
    #[serde(other)]
    Unknown,
}

/// Memory choice for a new project.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectMemoryChoice {
    Normal,
    Isolated,
}

/// Owner answer for a locked folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectFolderDecision {
    /// The folder is the project's new location.
    Moved,
    /// The nested folder belongs to the isolated project.
    PartOf,
    /// The folder is an ordinary project of its own.
    Separate,
}

/// Why the host did not create a project.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectCreateRefusal {
    /// Harwness already knows this folder.
    KnownProject,
    /// Harwness already knows the repository through its main checkout or a worktree.
    KnownRepository,
    /// Harwness already knows a folder below this one.
    KnownSubfolder,
    /// The folder lies inside a known project.
    KnownParent,
    /// The search below the folder reached its limit of 50,000 entries.
    ScanLimit,
    /// The home reached its limit of projects or isolated projects.
    ProjectLimit,
    /// The request ID was already used with other content.
    RequestMismatch,
    /// The host cannot check or create projects right now.
    Unavailable,
    #[serde(other)]
    Unknown,
}

/// Display name of a project next to its real key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMemoryName {
    pub project_key: String,
    pub label: String,
}

impl ProjectMemoryName {
    fn valid(&self) -> bool {
        label(&self.project_key) && label(&self.label)
    }
}

/// Switches of an isolated part. All are required on the wire, so a missing
/// switch never reads as off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMemorySettings {
    /// May read general memory.
    pub read_general: bool,
    /// May also read older entries of unknown origin. Only with `read_general`.
    pub include_unknown_origin: bool,
    /// May read knowledge of other projects.
    pub read_projects: bool,
    /// Other projects may read this part.
    pub released: bool,
}

impl ProjectMemorySettings {
    pub(crate) fn valid(&self) -> bool {
        self.read_general || !self.include_unknown_origin
    }
}

/// Memory statement of the host on a project or session row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMemoryBadge {
    pub state: ProjectMemoryState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ProjectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_id: Option<PartId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<ProjectMemorySettings>,
    /// Only on a session row whose new knowledge belongs to another project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learned_in: Option<ProjectMemoryName>,
}

/// One selected source, pinned to the release epoch the owner saw.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectSourceSelection {
    pub project_id: ProjectId,
    pub release_epoch: NonZeroU64,
}

/// At most [`MAX_SELECTED_SOURCES`] different projects, never `own` itself.
fn selection(sources: &[ProjectSourceSelection], own: Option<&ProjectId>) -> bool {
    let mut seen = HashSet::new();
    sources.len() <= MAX_SELECTED_SOURCES
        && sources
            .iter()
            .all(|source| own != Some(&source.project_id) && seen.insert(&source.project_id))
}

/// One released part that may be selected.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMemorySource {
    pub project_id: ProjectId,
    pub label: String,
    pub release_epoch: NonZeroU64,
}

/// Host-issued, single use and bound to the exact request. A client echoes it
/// only after the owner confirmed the shown effect, never automatically.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMemoryChallenge {
    pub confirmation: ProjectConfirmation,
    pub expires_at: Timestamp,
}

/// Memory settings of one project as the host verified them.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMemoryView {
    pub project_key: String,
    pub label: String,
    /// Echo of the requested hosted UIA. Absent = the host's local principal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<AssistantInstanceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ProjectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_id: Option<PartId>,
    /// Zero = the project is not registered.
    pub revision: u64,
    pub state: ProjectMemoryState,
    /// Only for an isolated memory the host verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<ProjectMemorySettings>,
    /// A pin that the sources reply does not list at the same epoch is shown
    /// as unavailable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected: Vec<ProjectSourceSelection>,
    /// Older general entries of unknown origin. Absent = not counted, not zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown_origin_entries: Option<u64>,
}

impl ProjectMemoryView {
    pub fn validate(&self) -> Result<(), PortError> {
        let state_ok = match self.state {
            ProjectMemoryState::Isolated => {
                self.project_id.is_some() && self.part_id.is_some() && self.settings.is_some()
            }
            ProjectMemoryState::Ordinary => self.part_id.is_none() && self.settings.is_none(),
            _ => true,
        };
        if !label(&self.project_key)
            || !label(&self.label)
            || (self.revision == 0) != self.project_id.is_none()
            || !state_ok
            || self.settings.is_some_and(|settings| !settings.valid())
            || !selection(&self.selected, self.project_id.as_ref())
        {
            return Err(bad_reply());
        }
        Ok(())
    }

    pub fn validate_for(&self, target: &ProjectMemoryTarget) -> Result<(), PortError> {
        target.validate()?;
        self.validate()?;
        if self.project_key != target.project_key || self.instance_id != target.instance_id {
            return Err(bad_reply());
        }
        Ok(())
    }
}

/// Only active, released parts of the same UIA. Everything else is absent.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMemorySourcesResult {
    pub sources: Vec<ProjectMemorySource>,
}

impl ProjectMemorySourcesResult {
    pub fn validate(&self) -> Result<(), PortError> {
        let mut seen = HashSet::new();
        if self.sources.len() > MAX_ISOLATED_PROJECTS
            || self
                .sources
                .iter()
                .any(|source| !label(&source.label) || !seen.insert(&source.project_id))
        {
            return Err(bad_reply());
        }
        Ok(())
    }
}

/// `project.memory.get` and `project.memory.sources`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectMemoryTarget {
    /// Key of an existing project as the host lists it. Never empty.
    pub project_key: String,
    /// Selects a hosted UIA. Absent = the host's local UIA principal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<AssistantInstanceId>,
}

impl ProjectMemoryTarget {
    pub fn validate(&self) -> Result<(), PortError> {
        if !label(&self.project_key) {
            return Err(bad_request());
        }
        Ok(())
    }
}

/// `project.create`. The three switches belong to an isolated memory only.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCreateParams {
    /// Repeating the same ID with the same content creates nothing new.
    pub request_id: String,
    pub name: String,
    pub memory: ProjectMemoryChoice,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_general: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_projects: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub released: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<AssistantInstanceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<ProjectConfirmation>,
}

impl ProjectCreateParams {
    pub fn validate(&self) -> Result<(), PortError> {
        if !(1..=MAX_CLIENT_MSG_ID_BYTES).contains(&self.request_id.len())
            || !self.request_id.bytes().all(|b| b.is_ascii_graphic())
            || !is_safe_display_name(&self.name)
            // 80 characters can exceed the byte limit of every later reply and delete.
            || !label(&self.name)
            || (self.memory == ProjectMemoryChoice::Normal
                && (self.read_general || self.read_projects || self.released))
        {
            return Err(bad_request());
        }
        Ok(())
    }
}

/// `project.memory.update`. An absent value stays unchanged.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectMemoryUpdateParams {
    pub target: ProjectMemoryTarget,
    /// Absent only at revision 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ProjectId>,
    /// Zero registers an ordinary project by selecting a source.
    pub expected_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_general: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_unknown_origin: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_projects: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released: Option<bool>,
    /// Replaces the whole selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<ProjectSourceSelection>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<ProjectConfirmation>,
}

impl ProjectMemoryUpdateParams {
    pub fn validate(&self) -> Result<(), PortError> {
        self.target.validate()?;
        let switches = self.read_general.is_some()
            || self.include_unknown_origin.is_some()
            || self.read_projects.is_some()
            || self.released.is_some();
        if self.expected_revision == u64::MAX
            || (self.expected_revision == 0) != self.project_id.is_none()
            || (!switches && self.sources.is_none())
            || (self.expected_revision == 0 && switches)
            || (self.include_unknown_origin == Some(true) && self.read_general == Some(false))
            || self
                .sources
                .as_ref()
                .is_some_and(|sources| !selection(sources, self.project_id.as_ref()))
        {
            return Err(bad_request());
        }
        Ok(())
    }
}

/// `project.memory.relink`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectMemoryRelinkParams {
    /// The folder as the host lists it, never a path.
    pub project_key: String,
    pub project_id: ProjectId,
    pub expected_revision: u64,
    pub decision: ProjectFolderDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<ProjectConfirmation>,
}

impl ProjectMemoryRelinkParams {
    pub fn validate(&self) -> Result<(), PortError> {
        if !label(&self.project_key) || !(1..u64::MAX).contains(&self.expected_revision) {
            return Err(bad_request());
        }
        Ok(())
    }
}

/// `project.memory.delete`. Chats stay unless the owner selects them too.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectMemoryDeleteParams {
    pub target: ProjectMemoryTarget,
    pub project_id: ProjectId,
    pub part_id: PartId,
    pub expected_revision: u64,
    /// Typed by the owner. The host compares it exactly with the project name.
    pub name: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delete_chats: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<ProjectConfirmation>,
}

impl ProjectMemoryDeleteParams {
    pub fn validate(&self) -> Result<(), PortError> {
        self.target.validate()?;
        // A name derived from a folder need not be a safe display name.
        if !(1..u64::MAX).contains(&self.expected_revision) || !label(&self.name) {
            return Err(bad_request());
        }
        Ok(())
    }
}

/// Result of `project.create`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum ProjectCreateResult {
    /// `memory.project_key` is the real key. A client never derives it.
    Created {
        memory: Box<ProjectMemoryView>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<SessionId>,
    },
    ConfirmationRequired {
        challenge: ProjectMemoryChallenge,
    },
    Refused {
        reason: ProjectCreateRefusal,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        existing: Option<ProjectMemoryName>,
    },
    /// The outcome is uncertain: read again, never repeat automatically.
    #[serde(other)]
    Unknown,
}

impl ProjectCreateResult {
    pub fn validate_for(&self, params: &ProjectCreateParams) -> Result<(), PortError> {
        params.validate()?;
        let valid = match self {
            Self::Created { memory, .. } => {
                memory.validate()?;
                memory.instance_id == params.instance_id
                    && match params.memory {
                        ProjectMemoryChoice::Normal => memory.state == ProjectMemoryState::Ordinary,
                        ProjectMemoryChoice::Isolated => {
                            memory.state == ProjectMemoryState::Isolated
                                && memory.settings
                                    == Some(ProjectMemorySettings {
                                        read_general: params.read_general,
                                        include_unknown_origin: false,
                                        read_projects: params.read_projects,
                                        released: params.released,
                                    })
                        }
                    }
            }
            Self::Refused { existing, .. } => {
                existing.as_ref().is_none_or(ProjectMemoryName::valid)
            }
            Self::ConfirmationRequired { .. } | Self::Unknown => true,
        };
        if !valid {
            return Err(bad_reply());
        }
        Ok(())
    }
}

/// Result of `project.memory.update`, `.relink` and `.delete`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum ProjectMemoryChange {
    Applied {
        memory: Box<ProjectMemoryView>,
    },
    /// Nothing changed. `revision` is the current one.
    Conflict {
        revision: u64,
    },
    ConfirmationRequired {
        challenge: ProjectMemoryChallenge,
    },
    /// The one answer for unknown, unreleased and foreign sources.
    Unavailable,
    /// The outcome is uncertain: read again, never repeat automatically.
    #[serde(other)]
    Unknown,
}

impl ProjectMemoryChange {
    /// `expected` is the revision of the request. Relink callers pass `None`,
    /// because [`ProjectFolderDecision::Separate`] returns the revision of
    /// another project.
    pub fn validate_for(
        &self,
        target: &ProjectMemoryTarget,
        expected: Option<u64>,
    ) -> Result<(), PortError> {
        target.validate()?;
        let valid = match self {
            Self::Applied { memory } => {
                memory.validate_for(target)?;
                expected.is_none_or(|revision| memory.revision > revision)
            }
            Self::Conflict { revision } => expected != Some(*revision),
            Self::ConfirmationRequired { .. } | Self::Unavailable | Self::Unknown => true,
        };
        if !valid {
            return Err(bad_reply());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
