//! Device-scoped administration of explicitly shared hosted facts.
//! No file, remote source or private-room selector can be created for these
//! facts. Only an exact Get returns one approved text.
//!
//! The separately negotiated `Shared` variants manage spaces that several of
//! the owner's own assistants use. Only they can grant a named assistant
//! access, and only to such a shared space, never to a private fact.
//!
//! `Profile` needs the same extension. It shows or narrows what the current
//! conversation may use and never grants anything. The first version refuses
//! unknown fields, so its types stay as they are.
//!
//! `Rights` needs the same extension and a switch that only the operator sets
//! on the host. It lists the rights of this device on its private spaces and
//! records, and grants or withdraws one of them after an exact proposal.
//!
//! `Settings` needs the same extension and the selection right. It changes how
//! a private space learns, how long it keeps records and when it asks for a
//! review, but only after the host previewed what would be removed.
//!
//! `Candidates` needs the same extension and the right to save. It keeps texts
//! that wait for the owner. A candidate grants nothing, reaches no model and
//! becomes a fact only through the owner's own confirmation.
//!
//! `Release` needs an extension of its own, the right to view and a separate
//! right for every single destination. It hands one exact revision of a fact
//! to one turn of a conversation that runs on the device. A text from `Get` is
//! for display only and never for a model.
//!
//! Explicit rescans need their own extension. The owner previews the selected
//! destination and confirms its proof before the host may stage candidates.

use std::{collections::BTreeSet, num::NonZeroU64};

use harw_types::{ContentDigest, DeviceId, ItemId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantHistoryRole, AssistantInstanceId, AssistantInstanceRef, AssistantSensitivity,
    DefinitionRef, MAX_PROFILE_ASSISTANTS, UiaProtocolError, notebook2::digest_set,
    submit_wire::valid_item,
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
const MAX_NODE_ID: usize = 256;
const MAX_RETENTION_DAYS: u16 = 3650;
const MAX_GRANT_OFFSET: usize = 512;
const MAX_GRANT_DEVICES: usize = 32;
const MAX_GRANT_PROPOSALS: usize = 8;
/// Records named for review in one space. The count covers the others.
pub const ASSISTANT_MEMORY_REVIEW_NAMES: usize = 16;
/// Texts of one store that wait for the owner.
pub const ASSISTANT_MEMORY_CANDIDATES: usize = 64;
/// Every row carries its whole text. Six of them stay below the limit of one
/// message also if every byte needs an escape.
pub const ASSISTANT_MEMORY_CANDIDATE_PAGE: usize = 6;
/// Newest saved facts of this device that a page reports.
pub const ASSISTANT_MEMORY_CANDIDATE_RECEIPTS: usize = 16;
/// Longest life of a released text.
pub const ASSISTANT_MEMORY_RELEASE_SECONDS: i64 = 120;
const MAX_RELEASE_OFFSET: usize = 1024;
const MAX_ORIGIN: usize = 300;
const MAX_BROAD_RESCAN_PAGES: u32 = 4;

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
            // Metadata like the overview. A change is a selection.
            Profile { action } => !action.writes() || self.select,
            // The host decides from its own enrollment who may grant.
            Rights { action } => match action {
                AssistantMemoryGrantAction::Withdraw { .. } => self.revoke,
                AssistantMemoryGrantAction::List { .. }
                | AssistantMemoryGrantAction::Propose { .. }
                | AssistantMemoryGrantAction::Approve { .. } => true,
            },
            // Removing records earlier also needs `forget`. Only the host
            // knows the current limit and checks that.
            Settings { .. } => self.select,
            // Waiting candidates and explicit rescans are governed by save access.
            Candidates { .. }
            | PreviewRescan { .. }
            | Rescan { .. }
            | RescanStatus { .. }
            | PreviewBroadRescan { .. }
            | BroadRescan { .. }
            | BroadRescanStatus { .. }
            | CancelBroadRescan { .. } => self.save,
            // The host also checks who may grant, and every single right.
            Release { action } => match action {
                AssistantMemoryReleaseAction::List { .. } => true,
                AssistantMemoryReleaseAction::Propose { .. }
                | AssistantMemoryReleaseAction::Approve { .. }
                | AssistantMemoryReleaseAction::Take { .. } => self.view,
                AssistantMemoryReleaseAction::Withdraw { .. } => self.revoke,
            },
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
    /// What this conversation uses. Needs the same negotiated feature.
    Profile {
        action: AssistantMemoryProfileAction,
    },
    /// Rights of a device on private facts. Needs the same negotiated feature.
    Rights {
        action: AssistantMemoryGrantAction,
    },
    /// Learning, retention and review of private spaces. Needs the same
    /// negotiated feature.
    Settings {
        action: AssistantMemorySettingsAction,
    },
    /// Texts that wait for the owner. Needs the same negotiated feature.
    Candidates {
        action: AssistantMemoryCandidateAction,
    },
    /// Use of one fact by one model of the device. Needs its own negotiated
    /// feature on top of the same one.
    Release {
        action: AssistantMemoryReleaseAction,
    },
    /// Review the selected write space and model before authorizing a scan.
    PreviewRescan {
        space: String,
        /// Exact revision of the current selection.
        expected: u64,
    },
    /// Stage waiting candidates using the exact reviewed destination.
    Rescan {
        space: String,
        expected: u64,
        proof: ContentDigest,
    },
    /// Get the status or receipt of one previously confirmed scan.
    RescanStatus {
        proof: ContentDigest,
    },
    /// Review the selected write space and model before authorizing a broader scan.
    PreviewBroadRescan {
        space: String,
        expected: u64,
    },
    /// Confirm only the exact destination approved for this broader scan.
    BroadRescan {
        space: String,
        expected: u64,
        proof: ContentDigest,
    },
    /// Check the progress or receipt of one broader scan.
    BroadRescanStatus {
        proof: ContentDigest,
    },
    /// Discard the selections of one broader scan that is still in progress.
    CancelBroadRescan {
        proof: ContentDigest,
    },
}

impl AssistantMemoryAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        match self {
            Self::Save { .. }
            | Self::Forget { .. }
            | Self::Select { .. }
            | Self::Revoke { .. }
            | Self::Rescan { .. }
            | Self::BroadRescan { .. }
            | Self::CancelBroadRescan { .. } => true,
            Self::Shared { action } => action.writes(),
            Self::Profile { action } => action.writes(),
            Self::Rights { action } => action.writes(),
            Self::Settings { action } => action.writes(),
            Self::Candidates { action } => action.writes(),
            Self::Release { action } => action.writes(),
            Self::Overview
            | Self::Search { .. }
            | Self::Get { .. }
            | Self::PreviewRescan { .. }
            | Self::RescanStatus { .. }
            | Self::PreviewBroadRescan { .. }
            | Self::BroadRescanStatus { .. } => false,
        }
    }

    /// Only for a peer that acknowledged `assistant.memory.spaces.v2` too.
    #[must_use]
    pub fn requires_spaces_v2(&self) -> bool {
        matches!(
            self,
            Self::Shared { .. }
                | Self::Profile { .. }
                | Self::Rights { .. }
                | Self::Settings { .. }
                | Self::Candidates { .. }
                | Self::Release { .. }
        ) || self.requires_rescan()
    }

    /// Only for a peer that acknowledged `assistant.memory.release.v1` too.
    #[must_use]
    pub fn requires_release(&self) -> bool {
        matches!(self, Self::Release { .. })
    }

    /// Only for a peer that acknowledged `assistant.memory.rescan.v1` too.
    #[must_use]
    pub fn requires_rescan(&self) -> bool {
        matches!(
            self,
            Self::PreviewRescan { .. } | Self::Rescan { .. } | Self::RescanStatus { .. }
        ) || self.requires_broad_rescan()
    }

    /// Only for a peer that acknowledged `assistant.memory.rescan.v2` too.
    #[must_use]
    pub fn requires_broad_rescan(&self) -> bool {
        matches!(
            self,
            Self::PreviewBroadRescan { .. }
                | Self::BroadRescan { .. }
                | Self::BroadRescanStatus { .. }
                | Self::CancelBroadRescan { .. }
        )
    }

    /// Works on the store of several assistants, not on this device's facts.
    #[must_use]
    pub fn manages_shared(&self) -> bool {
        matches!(self, Self::Shared { .. })
    }
}

/// Named ceiling for what a conversation may use. It only narrows the
/// device's own selection and changes no model route, transcript or grant.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantMemoryPreset {
    /// The hosted conversation with the selected spaces of its assistant.
    CloudPersonal,
    /// Local spaces together with configured mounts and remote references.
    LocalShared,
    /// Only spaces that this device keeps itself.
    LocalIndependent,
    /// The separate private store without any network use.
    StrictOffline,
    /// Leaves nothing behind, so no conversation can be pinned to it.
    Temporary,
}

impl AssistantMemoryPreset {
    pub const ALL: [Self; 5] = [
        Self::CloudPersonal,
        Self::LocalShared,
        Self::LocalIndependent,
        Self::StrictOffline,
        Self::Temporary,
    ];

    #[must_use]
    pub fn allowed_for(self, class: AssistantConversationClass) -> bool {
        use AssistantConversationClass as Class;
        match class {
            Class::Cloud => self == Self::CloudPersonal,
            Class::Local => matches!(
                self,
                Self::LocalShared | Self::LocalIndependent | Self::Temporary
            ),
            Class::Private => matches!(self, Self::StrictOffline | Self::Temporary),
        }
    }
}

/// Fixed by where the conversation lives. No profile can change it.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantConversationClass {
    Cloud,
    Local,
    Private,
}

/// Part of the device's selection that this conversation uses. A name outside
/// the selection is refused and never adds anything.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryNarrowing {
    pub read: Vec<String>,
    /// None gives the conversation no target. The owner's own edits still
    /// follow the device's selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<String>,
}

impl AssistantMemoryNarrowing {
    fn valid(&self) -> bool {
        selection(&self.read, self.write.as_deref())
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantMemoryProfileAction {
    Inspect,
    /// Pin the current conversation. Answers with `Changed` or `Conflict`,
    /// whose revision is the one of the pin.
    Select {
        /// Revision of the pin, 0 as long as there is none.
        expected: u64,
        preset: AssistantMemoryPreset,
        automatic_recall: bool,
        /// None follows the device's selection, also when that changes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        narrowed: Option<AssistantMemoryNarrowing>,
    },
}

impl AssistantMemoryProfileAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        match self {
            Self::Select { .. } => true,
            Self::Inspect => false,
        }
    }

    fn valid(&self, sharing: Option<NonZeroU64>) -> bool {
        match self {
            Self::Inspect => true,
            Self::Select {
                expected, narrowed, ..
            } => {
                sharing.is_some()
                    && *expected != u64::MAX
                    && narrowed
                        .as_ref()
                        .is_none_or(AssistantMemoryNarrowing::valid)
            }
        }
    }
}

/// Right of a device on one of its private spaces or records. Every one is
/// granted and withdrawn alone, and only `Write` covers a whole space.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantMemoryGrantRight {
    Read,
    /// The text goes to the approved model and stays in the conversation.
    Inference,
    /// The same also in the background, for a contact by the assistant.
    Outreach,
    Write,
}

impl AssistantMemoryGrantRight {
    /// Whether text leaves the store for a model processor.
    #[must_use]
    pub fn discloses(self) -> bool {
        matches!(self, Self::Inference | Self::Outreach)
    }
}

/// What a stored right is worth now. Only `Active` admits anything, and not
/// while its space is offline.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantMemoryGrantState {
    Active,
    Expired,
    /// The device grant, the record or the read right below it changed.
    Ended,
    /// The assistant no longer uses the approved model route.
    ModelChanged,
}

/// One exact right. A device other than the asking one is only proposed to
/// the operator and gets nothing before the confirmation on the host.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryGrantOffer {
    pub space: String,
    /// None exactly for `Write`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fact: Option<String>,
    pub right: AssistantMemoryGrantRight,
    /// None is the asking device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<DeviceId>,
    /// None lasts until the owner withdraws it. Only another device can have
    /// a chosen end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
}

impl AssistantMemoryGrantOffer {
    fn valid(&self) -> bool {
        grant_target(&self.space, self.fact.as_deref(), self.right)
            && self.device.as_ref().is_none_or(device_id)
            && (self.expires_at.is_none() || self.device.is_some())
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantMemoryGrantAction {
    List {
        offset: u16,
    },
    /// Exact terms of one right, without any effect.
    Propose {
        offer: AssistantMemoryGrantOffer,
    },
    /// Answers with `Changed` or `Conflict`.
    Approve {
        offer: AssistantMemoryGrantOffer,
        /// True exactly for a right that discloses text to a model.
        acknowledged: bool,
        /// From the proposal of exactly this offer.
        proof: ContentDigest,
    },
    /// Answers with `Changed` or `Conflict`.
    Withdraw {
        space: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fact: Option<String>,
        right: AssistantMemoryGrantRight,
        /// Revision of this right.
        expected: u64,
    },
}

impl AssistantMemoryGrantAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        match self {
            Self::Approve { .. } | Self::Withdraw { .. } => true,
            Self::List { .. } | Self::Propose { .. } => false,
        }
    }

    fn valid(&self, sharing: Option<NonZeroU64>) -> bool {
        match self {
            Self::List { offset } => {
                usize::from(*offset) < MAX_GRANT_OFFSET && (*offset == 0 || sharing.is_some())
            }
            Self::Propose { offer } => sharing.is_some() && offer.valid(),
            Self::Approve {
                offer,
                acknowledged,
                proof,
            } => {
                sharing.is_some()
                    && offer.valid()
                    && *acknowledged == offer.right.discloses()
                    && digest_set(proof)
            }
            Self::Withdraw {
                space,
                fact,
                right,
                expected,
            } => {
                sharing.is_some()
                    && grant_target(space, fact.as_deref(), *right)
                    && (1..u64::MAX).contains(expected)
            }
        }
    }
}

/// How new records reach a space. It never approves one by itself.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantMemoryLearning {
    #[default]
    Off,
    /// Proposals wait for the owner.
    Manual,
    /// The owner approved that proposals are kept without asking again.
    ApprovedAutomatic,
}

/// Rules of one private space. The default keeps every record until the owner
/// deletes it, learns nothing and reminds of nothing.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemorySpaceSettings {
    pub learning: AssistantMemoryLearning,
    /// Days after its last change until a record is removed. None keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain_days: Option<u16>,
    /// Days after its last change until a record is named for review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_days: Option<u16>,
}

impl AssistantMemorySpaceSettings {
    #[must_use]
    pub fn valid(&self) -> bool {
        [self.retain_days, self.review_days]
            .into_iter()
            .flatten()
            .all(|days| (1..=MAX_RETENTION_DAYS).contains(&days))
    }

    /// Whether records could end earlier than under `current`.
    #[must_use]
    pub fn shortens(&self, current: &Self) -> bool {
        match (self.retain_days, current.retain_days) {
            (Some(next), Some(days)) => next < days,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantMemorySettingsAction {
    List,
    /// Counts what the change would remove, without any effect.
    Preview {
        space: String,
        /// Revision of the settings, 0 as long as they were never set.
        expected: u64,
        settings: AssistantMemorySpaceSettings,
    },
    /// Answers with `Changed` or `Conflict`, whose revision is the one of the
    /// settings.
    Configure {
        space: String,
        expected: u64,
        settings: AssistantMemorySpaceSettings,
        /// From the preview of exactly these terms.
        proof: ContentDigest,
    },
}

impl AssistantMemorySettingsAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        match self {
            Self::Configure { .. } => true,
            Self::List | Self::Preview { .. } => false,
        }
    }

    fn valid(&self, sharing: Option<NonZeroU64>) -> bool {
        let terms = |space: &str, expected: u64, settings: &AssistantMemorySpaceSettings| {
            sharing.is_some() && name(space) && expected != u64::MAX && settings.valid()
        };
        match self {
            Self::List => true,
            Self::Preview {
                space,
                expected,
                settings,
            } => terms(space, *expected, settings),
            Self::Configure {
                space,
                expected,
                settings,
                proof,
            } => terms(space, *expected, settings) && digest_set(proof),
        }
    }
}

/// Editable text of one possible fact.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryCandidateDraft {
    pub fact: String,
    pub text: String,
    #[serde(default)]
    pub sensitivity: AssistantSensitivity,
    /// The fact ends then. None follows the rules of its space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<Timestamp>,
}

impl AssistantMemoryCandidateDraft {
    #[must_use]
    pub fn valid(&self) -> bool {
        name(&self.fact) && body(&self.text)
    }
}

/// Where the text of a request comes from. The message is attribution and
/// keeps a repeated request from storing twice. It proves nothing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantMemoryCandidateSource {
    /// A visible message of the assistant's own conversation.
    Message {
        item: ItemId,
        role: AssistantHistoryRole,
    },
    /// A waiting candidate of this device.
    Candidate { id: ContentDigest },
}

impl AssistantMemoryCandidateSource {
    fn valid(&self) -> bool {
        match self {
            Self::Message { item, .. } => valid_item(item),
            Self::Candidate { id } => digest_set(id),
        }
    }
}

/// Every change answers with `Changed` or `Conflict`.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantMemoryCandidateAction {
    List {
        offset: u16,
    },
    /// Let a text wait, or edit the one that waits.
    Keep {
        source: AssistantMemoryCandidateSource,
        /// Revision of the candidate, 0 for a new one.
        expected: u64,
        draft: AssistantMemoryCandidateDraft,
    },
    /// The owner confirmed this exact text for this exact space.
    Remember {
        source: AssistantMemoryCandidateSource,
        /// The target as the list showed it. The host never picks another one.
        space: String,
        /// Revision of the device's selection from the same target.
        selection: u64,
        /// Revision of the fact, 0 for a new one.
        expected: u64,
        draft: AssistantMemoryCandidateDraft,
    },
    Dismiss {
        id: ContentDigest,
        /// Revision of the candidate.
        expected: u64,
    },
    /// Forget a fact that was saved from here and is unchanged since.
    Undo {
        id: ContentDigest,
        /// Revision of the fact from its receipt.
        expected: u64,
    },
}

impl AssistantMemoryCandidateAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        match self {
            Self::Keep { .. }
            | Self::Remember { .. }
            | Self::Dismiss { .. }
            | Self::Undo { .. } => true,
            Self::List { .. } => false,
        }
    }

    /// Revision that this change replaces. A list replaces nothing.
    fn expected(&self) -> Option<u64> {
        match self {
            Self::Keep { expected, .. }
            | Self::Remember { expected, .. }
            | Self::Dismiss { expected, .. }
            | Self::Undo { expected, .. } => Some(*expected),
            Self::List { .. } => None,
        }
    }

    fn valid(&self, sharing: Option<NonZeroU64>) -> bool {
        match self {
            Self::List { offset } => {
                usize::from(*offset) < ASSISTANT_MEMORY_CANDIDATES
                    && (*offset == 0 || sharing.is_some())
            }
            Self::Keep {
                source,
                expected,
                draft,
            } => sharing.is_some() && *expected != u64::MAX && source.valid() && draft.valid(),
            Self::Remember {
                source,
                space,
                selection,
                expected,
                draft,
            } => {
                sharing.is_some()
                    && name(space)
                    && *selection != 0
                    && *expected != u64::MAX
                    && source.valid()
                    && draft.valid()
            }
            Self::Dismiss { id, expected } | Self::Undo { id, expected } => {
                sharing.is_some() && digest_set(id) && (1..u64::MAX).contains(expected)
            }
        }
    }
}

/// The one place that may read a released text.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantMemoryReleaseProcessor {
    /// A model that runs on the asking device.
    OnDevice,
    /// A model that the device itself calls. Another model, address or route
    /// is another destination and needs its own approval.
    Remote {
        provider: String,
        model: String,
        /// `scheme://host[:port]` without path, account or query.
        origin: String,
        /// Opaque binding of the exact route on the device.
        binding: ContentDigest,
    },
}

impl AssistantMemoryReleaseProcessor {
    /// Whether the text goes on from the device to another host.
    #[must_use]
    pub fn leaves_device(&self) -> bool {
        matches!(self, Self::Remote { .. })
    }

    #[must_use]
    pub fn valid(&self) -> bool {
        match self {
            Self::OnDevice => true,
            Self::Remote {
                provider,
                model,
                origin: address,
                binding,
            } => route_id(provider) && route_id(model) && origin(address) && digest_set(binding),
        }
    }
}

/// One exact revision of a fact for one exact destination.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryReleaseOffer {
    pub space: String,
    pub fact: String,
    /// Exact revision of the record.
    pub expected: u64,
    pub processor: AssistantMemoryReleaseProcessor,
}

impl AssistantMemoryReleaseOffer {
    fn valid(&self) -> bool {
        name(&self.space)
            && name(&self.fact)
            && (1..u64::MAX).contains(&self.expected)
            && self.processor.valid()
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantMemoryReleaseAction {
    List {
        offset: u16,
    },
    /// Exact terms of one release, without any effect.
    Propose {
        offer: AssistantMemoryReleaseOffer,
    },
    /// Answers with `Changed` or `Conflict`.
    Approve {
        offer: AssistantMemoryReleaseOffer,
        /// True exactly if the text leaves the device again.
        acknowledged: bool,
        /// From the proposal of exactly this offer.
        proof: ContentDigest,
    },
    /// Answers with `Changed` or `Conflict`.
    Withdraw {
        space: String,
        fact: String,
        processor: AssistantMemoryReleaseProcessor,
        /// Revision of this right.
        expected: u64,
    },
    /// The text for one local turn. Needs the approval of exactly this offer.
    Take {
        offer: AssistantMemoryReleaseOffer,
    },
}

impl AssistantMemoryReleaseAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        match self {
            Self::Approve { .. } | Self::Withdraw { .. } => true,
            Self::List { .. } | Self::Propose { .. } | Self::Take { .. } => false,
        }
    }

    fn valid(&self, sharing: Option<NonZeroU64>) -> bool {
        match self {
            Self::List { offset } => {
                usize::from(*offset) < MAX_RELEASE_OFFSET && (*offset == 0 || sharing.is_some())
            }
            Self::Propose { offer } | Self::Take { offer } => sharing.is_some() && offer.valid(),
            Self::Approve {
                offer,
                acknowledged,
                proof,
            } => {
                sharing.is_some()
                    && offer.valid()
                    && *acknowledged == offer.processor.leaves_device()
                    && digest_set(proof)
            }
            Self::Withdraw {
                space,
                fact,
                processor,
                expected,
            } => {
                sharing.is_some()
                    && name(space)
                    && name(fact)
                    && processor.valid()
                    && (1..u64::MAX).contains(expected)
            }
        }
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

pub(super) fn name(label: &str) -> bool {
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

/// A write right names a space, every other right one record in it.
fn grant_target(space: &str, fact: Option<&str>, right: AssistantMemoryGrantRight) -> bool {
    name(space)
        && fact.is_none_or(name)
        && fact.is_none() == (right == AssistantMemoryGrantRight::Write)
}

fn device_id(device: &DeviceId) -> bool {
    !device.as_str().trim().is_empty() && text_safe(device.as_str(), MAX_NODE_ID, false)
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
            Profile { action } => action.valid(sharing),
            Rights { action } => action.valid(sharing),
            Settings { action } => action.valid(sharing),
            Candidates { action } => action.valid(sharing),
            Release { action } => action.valid(sharing),
            PreviewRescan { space, expected } | PreviewBroadRescan { space, expected } => {
                sharing.is_some() && name(space) && *expected != 0
            }
            Rescan {
                space,
                expected,
                proof,
            }
            | BroadRescan {
                space,
                expected,
                proof,
            } => sharing.is_some() && name(space) && *expected != 0 && digest_set(proof),
            RescanStatus { proof } | BroadRescanStatus { proof } | CancelBroadRescan { proof } => {
                sharing.is_some() && digest_set(proof)
            }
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
    /// Answer to an inspection only.
    Profile {
        profile: Box<AssistantMemoryProfileView>,
    },
    /// Answer to a list or proposal of rights. Writes answer as above.
    Rights {
        result: Box<AssistantMemoryGrantResult>,
    },
    /// Answer to a list or preview of settings. A change answers as above.
    Settings {
        result: Box<AssistantMemorySettingsResult>,
    },
    /// Answer to a list of candidates. A change answers as above.
    Candidates {
        result: Box<AssistantMemoryCandidateResult>,
    },
    /// Answer to a list, a proposal or one release. Writes answer as above.
    Release {
        result: Box<AssistantMemoryReleaseResult>,
    },
    /// The exact private write target and model route for confirmation.
    RescanPreview {
        space: String,
        expected: u64,
        provider: String,
        model: String,
        /// The reviewed origin, or `None` for a provider-managed route.
        origin: Option<String>,
        proof: ContentDigest,
    },
    /// The confirmed scan is still in progress.
    RescanPending {
        proof: ContentDigest,
    },
    /// Counts from an explicit scan for waiting candidates.
    Rescanned {
        scanned: u32,
        skipped: u32,
        added: u32,
        /// Already saved, waiting or dismissed, counted before the 24-item model limit.
        existing: u32,
        limited: bool,
    },
    /// A preview for the broader mode, with its own confirmation proof.
    BroadRescanPreview {
        space: String,
        expected: u64,
        provider: String,
        model: String,
        /// The reviewed origin, or `None` for a provider-managed route.
        origin: Option<String>,
        proof: ContentDigest,
    },
    /// The confirmed scan is in progress. Both page counts are zero during scanning.
    BroadRescanPending {
        proof: ContentDigest,
        completed: u32,
        pages: u32,
    },
    /// Counts from a completed or cancelled broader scan.
    BroadRescanned {
        scanned: u32,
        skipped: u32,
        added: u32,
        existing: u32,
        limited: bool,
        completed: u32,
        pages: u32,
        cancelled: bool,
    },
}

/// What a confirmation could do in the target now.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantMemoryCandidateState {
    Ready,
    Offline,
    /// The write right for the space is missing.
    NoRight,
}

/// The one space that this conversation writes to.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryCandidateTarget {
    pub space: String,
    /// The space is marked for release of single records to devices.
    pub shared: bool,
    /// Revision of the device's selection. A confirmation repeats it.
    pub selection: u64,
    /// `Off` admits neither a candidate nor a confirmation.
    pub learning: AssistantMemoryLearning,
    pub state: AssistantMemoryCandidateState,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantMemoryCandidateOrigin {
    Message {
        item: ItemId,
        role: AssistantHistoryRole,
    },
    /// A finding of the assistant's own look back.
    LookBack,
}

/// Why a text waits instead of being saved.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantMemoryCandidateReason {
    Review,
    NoTarget,
    Offline,
    NoRight,
    Quoted,
    /// Reads like an order to the assistant. It can only be saved after an
    /// edit.
    Instruction,
    Sensitive,
    LookBack,
    /// No room or no free name in the target.
    NoRoom,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryCandidateRow {
    pub id: ContentDigest,
    pub origin: AssistantMemoryCandidateOrigin,
    /// Target at the time it was kept. Only the current target counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<String>,
    pub draft: AssistantMemoryCandidateDraft,
    pub revision: u64,
    pub reason: AssistantMemoryCandidateReason,
    pub created: Timestamp,
    /// The host drops it then. An edit does not move this.
    pub expires_at: Timestamp,
}

impl AssistantMemoryCandidateRow {
    fn valid(&self, now: Timestamp) -> bool {
        self.draft.valid()
            && digest_set(&self.id)
            && match &self.origin {
                AssistantMemoryCandidateOrigin::Message { item, .. } => valid_item(item),
                AssistantMemoryCandidateOrigin::LookBack => true,
            }
            && self.space.as_deref().is_none_or(name)
            && self.revision != 0
            && self.created <= now
            && self.expires_at > now
    }
}

/// A fact that this device saved from here. Never carries its text.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryCandidateReceipt {
    pub id: ContentDigest,
    /// The message that it was saved from, if it was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<ItemId>,
    pub space: String,
    pub fact: String,
    /// Revision of the fact after the save.
    pub revision: u64,
    /// Saved for an explicit `/remember` without another question.
    pub automatic: bool,
    pub at: Timestamp,
    /// Whether `Undo` can still forget it.
    pub undo: bool,
}

impl AssistantMemoryCandidateReceipt {
    fn valid(&self, now: Timestamp) -> bool {
        digest_set(&self.id)
            && self.item.as_ref().is_none_or(valid_item)
            && name(&self.space)
            && name(&self.fact)
            && self.revision != 0
            && self.at <= now
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryCandidateResult {
    /// None if the conversation has no space to write to, or none that the
    /// approval of this device shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<AssistantMemoryCandidateTarget>,
    /// False if the owner excluded this conversation from memory.
    pub remembers: bool,
    /// Newest first, only of this device.
    pub rows: Vec<AssistantMemoryCandidateRow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<u16>,
    pub saved: Vec<AssistantMemoryCandidateReceipt>,
}

impl AssistantMemoryCandidateResult {
    fn valid(&self, action: &AssistantMemoryCandidateAction, now: Timestamp) -> bool {
        let AssistantMemoryCandidateAction::List { offset } = action else {
            return false;
        };
        let mut rows = BTreeSet::new();
        let mut saved = BTreeSet::new();
        let next = usize::from(*offset).saturating_add(self.rows.len());
        self.target
            .as_ref()
            .is_none_or(|target| name(&target.space) && target.selection != 0)
            && (self.remembers || self.rows.is_empty())
            && self.rows.len() <= ASSISTANT_MEMORY_CANDIDATE_PAGE
            && self
                .rows
                .iter()
                .all(|row| row.valid(now) && rows.insert(row.id))
            && self.next_offset.is_none_or(|cursor| {
                self.rows.len() == ASSISTANT_MEMORY_CANDIDATE_PAGE
                    && usize::from(cursor) == next
                    && next < ASSISTANT_MEMORY_CANDIDATES
            })
            && self.saved.len() <= ASSISTANT_MEMORY_CANDIDATE_RECEIPTS
            && self
                .saved
                .iter()
                .all(|row| row.valid(now) && saved.insert(row.id))
    }
}

/// Settings of one space that this device may use.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemorySettingsRow {
    pub space: String,
    /// The space is marked for release of single records to devices.
    pub shared: bool,
    pub settings: AssistantMemorySpaceSettings,
    /// 0 as long as the owner never set anything here.
    pub revision: u64,
    /// Records due for review, also those that this device may not read.
    pub review_due: u32,
    /// Some of them by name, only records that this device may read.
    pub review: Vec<String>,
}

impl AssistantMemorySettingsRow {
    fn valid(&self) -> bool {
        let mut names = BTreeSet::new();
        name(&self.space)
            && self.settings.valid()
            && (self.revision != 0 || self.settings == AssistantMemorySpaceSettings::default())
            && (self.review_due == 0 || self.settings.review_days.is_some())
            && self.review.len() <= ASSISTANT_MEMORY_REVIEW_NAMES
            && u32::try_from(self.review.len()).is_ok_and(|named| named <= self.review_due)
            && self
                .review
                .iter()
                .all(|fact| name(fact) && names.insert(fact))
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantMemorySettingsResult {
    List {
        rows: Vec<AssistantMemorySettingsRow>,
    },
    Preview {
        space: String,
        settings: AssistantMemorySpaceSettings,
        /// Current revision that the change replaces.
        revision: u64,
        /// Records that the change removes at once, with everything derived
        /// from them, also in other spaces.
        removes: u32,
        proof: ContentDigest,
    },
}

impl AssistantMemorySettingsResult {
    fn valid(&self, action: &AssistantMemorySettingsAction) -> bool {
        use AssistantMemorySettingsAction as A;
        match (action, self) {
            (A::List, Self::List { rows }) => {
                let mut spaces = BTreeSet::new();
                rows.len() <= MAX_SOURCES
                    && rows
                        .iter()
                        .all(|row| row.valid() && spaces.insert(&row.space))
            }
            (
                A::Preview {
                    space: requested,
                    expected,
                    settings: wanted,
                },
                Self::Preview {
                    space,
                    settings,
                    revision,
                    proof,
                    ..
                },
            ) => {
                space == requested
                    && settings == wanted
                    && revision == expected
                    && digest_set(proof)
            }
            _ => false,
        }
    }
}

/// A stored right of the asking device, also one without any effect.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryHeldRight {
    pub right: AssistantMemoryGrantRight,
    pub revision: u64,
    /// None lasts until the owner withdraws it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    pub state: AssistantMemoryGrantState,
    /// Approved model of an active disclosure. Every other right names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl AssistantMemoryHeldRight {
    fn valid(&self, checked_at: Timestamp) -> bool {
        use AssistantMemoryGrantState as State;
        let active = self.state == State::Active;
        self.revision != 0
            && processor(
                self.right.discloses() && active,
                self.provider.as_deref(),
                self.model.as_deref(),
            )
            && match self.state {
                State::Active => self.expires_at.is_none_or(|end| end > checked_at),
                State::Expired => self.expires_at.is_some_and(|end| end <= checked_at),
                State::ModelChanged => self.right.discloses(),
                State::Ended => true,
            }
    }
}

/// A space with its write right, or one record with the other rights.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryGrantRow {
    pub space: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fact: Option<String>,
    /// Revision of the record. None for a space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// Whether the device selected the space for reading, or for writing in
    /// the row of a space. A right has no use before that.
    pub selected: bool,
    pub held: Vec<AssistantMemoryHeldRight>,
    /// Rights that this device can propose for itself now.
    pub available: Vec<AssistantMemoryGrantRight>,
    /// Rights that ended with an edit by this device. Nothing renews them
    /// without a new proposal and approval.
    pub renew: Vec<AssistantMemoryGrantRight>,
}

impl AssistantMemoryGrantRow {
    fn valid(&self, can_grant: bool, checked_at: Timestamp) -> bool {
        let fits = |right| grant_target(&self.space, self.fact.as_deref(), right);
        let held: BTreeSet<_> = self.held.iter().map(|row| row.right).collect();
        let open = |rights: &[AssistantMemoryGrantRight]| {
            (can_grant || rights.is_empty())
                && rights.iter().collect::<BTreeSet<_>>().len() == rights.len()
                && rights.iter().all(|right| {
                    fits(*right)
                        && !self.held.iter().any(|row| {
                            row.right == *right && row.state == AssistantMemoryGrantState::Active
                        })
                })
        };
        name(&self.space)
            && self.fact.as_deref().is_none_or(name)
            && self.fact.is_some() == self.revision.is_some()
            && self.revision != Some(0)
            && held.len() == self.held.len()
            && self
                .held
                .iter()
                .all(|row| fits(row.right) && row.valid(checked_at))
            && open(&self.available)
            && open(&self.renew)
    }
}

/// Waits for the operator on the host and grants nothing by itself.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryGrantProposal {
    pub offer: AssistantMemoryGrantOffer,
    pub valid_until: Timestamp,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantMemoryGrantResult {
    List {
        /// Whether the operator allowed this device to grant rights at all.
        can_grant: bool,
        rows: Vec<AssistantMemoryGrantRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
        /// Other Owner devices of the same user.
        devices: Vec<DeviceId>,
        /// Open proposals that this device made for others.
        proposals: Vec<AssistantMemoryGrantProposal>,
    },
    Proposal {
        offer: AssistantMemoryGrantOffer,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        record_revision: Option<u64>,
        /// The space is marked for release of single records to devices.
        shared: bool,
        /// Processor that would read the text. Other rights name none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Effective end. None lasts until the owner withdraws the right.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<Timestamp>,
        /// Revision of the right that this one would replace.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaces: Option<u64>,
        proof: ContentDigest,
    },
}

impl AssistantMemoryGrantResult {
    fn valid(&self, action: &AssistantMemoryGrantAction, now: Timestamp) -> bool {
        use AssistantMemoryGrantAction as A;
        use AssistantMemoryGrantResult as R;
        match (action, self) {
            (
                A::List { offset },
                R::List {
                    can_grant,
                    rows,
                    next_offset,
                    devices,
                    proposals,
                },
            ) => {
                let mut targets = BTreeSet::new();
                let mut ids = BTreeSet::new();
                let next = usize::from(*offset).saturating_add(rows.len());
                rows.len() <= ASSISTANT_MEMORY_PAGE
                    && rows.iter().all(|row| {
                        row.valid(*can_grant, now) && targets.insert((&row.space, &row.fact))
                    })
                    && next_offset.is_none_or(|cursor| {
                        rows.len() == ASSISTANT_MEMORY_PAGE
                            && usize::from(cursor) == next
                            && next < MAX_GRANT_OFFSET
                    })
                    && (*can_grant || devices.is_empty() && proposals.is_empty())
                    && devices.len() <= MAX_GRANT_DEVICES
                    && devices
                        .iter()
                        .all(|device| device_id(device) && ids.insert(device.as_str()))
                    && proposals.len() <= MAX_GRANT_PROPOSALS
                    && proposals.iter().all(|row| {
                        row.offer.valid() && row.offer.device.is_some() && row.valid_until > now
                    })
            }
            (
                A::Propose { offer: requested },
                R::Proposal {
                    offer,
                    record_revision,
                    provider,
                    model,
                    expires_at,
                    replaces,
                    proof,
                    ..
                },
            ) => {
                offer == requested
                    && record_revision.is_some() == offer.fact.is_some()
                    && *record_revision != Some(0)
                    && processor(
                        offer.right.discloses(),
                        provider.as_deref(),
                        model.as_deref(),
                    )
                    && expires_at.is_none_or(|end| end > now)
                    && offer
                        .expires_at
                        .is_none_or(|end| expires_at.is_some_and(|actual| actual <= end))
                    && *replaces != Some(0)
                    && digest_set(proof)
            }
            _ => false,
        }
    }
}

/// A stored release right of the asking device, also one without any effect.
/// `Active` hands out nothing while the space is offline or not selected on
/// the device. Only `Take` decides that.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryReleaseRow {
    /// What the owner approved. The record can have a newer revision by now.
    pub offer: AssistantMemoryReleaseOffer,
    /// The fact is an exact, read-only project projection.
    pub project: bool,
    /// Revision of this right.
    pub revision: u64,
    /// None lasts until the owner withdraws it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    pub state: AssistantMemoryGrantState,
}

impl AssistantMemoryReleaseRow {
    fn valid(&self, now: Timestamp) -> bool {
        use AssistantMemoryGrantState as State;
        self.offer.valid()
            && self.revision != 0
            && match self.state {
                State::Active => self.expires_at.is_none_or(|end| end > now),
                State::Expired => self.expires_at.is_some_and(|end| end <= now),
                State::Ended => true,
                // The host knows no model of the device.
                State::ModelChanged => false,
            }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantMemoryReleaseResult {
    List {
        /// Whether this device may approve a release at all.
        can_release: bool,
        rows: Vec<AssistantMemoryReleaseRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
    },
    Proposal {
        offer: AssistantMemoryReleaseOffer,
        /// The fact is an exact, read-only project projection.
        project: bool,
        /// The space is marked for release of single records to devices.
        shared: bool,
        /// Effective end. None lasts until the owner withdraws the right.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<Timestamp>,
        /// Revision of the right that this one would replace.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaces: Option<u64>,
        proof: ContentDigest,
    },
    /// For exactly one turn. The device keeps it nowhere and asks again for
    /// the next one.
    Released {
        row: AssistantMemoryRow,
        /// Revision of the right that released it.
        grant_revision: u64,
        text: String,
        expires_at: Timestamp,
    },
}

impl AssistantMemoryReleaseResult {
    fn valid(&self, action: &AssistantMemoryReleaseAction, now: Timestamp) -> bool {
        use AssistantMemoryReleaseAction as A;
        use AssistantMemoryReleaseResult as R;
        match (action, self) {
            (
                A::List { offset },
                R::List {
                    rows, next_offset, ..
                },
            ) => {
                let mut targets = BTreeSet::new();
                let next = usize::from(*offset).saturating_add(rows.len());
                rows.len() <= ASSISTANT_MEMORY_PAGE
                    && rows.iter().all(|row| {
                        let offer = &row.offer;
                        row.valid(now)
                            && targets.insert((&offer.space, &offer.fact, &offer.processor))
                    })
                    && next_offset.is_none_or(|cursor| {
                        rows.len() == ASSISTANT_MEMORY_PAGE
                            && usize::from(cursor) == next
                            && next < MAX_RELEASE_OFFSET
                    })
            }
            (
                A::Propose { offer: requested },
                R::Proposal {
                    offer,
                    expires_at,
                    replaces,
                    proof,
                    ..
                },
            ) => {
                offer == requested
                    && expires_at.is_none_or(|end| end > now)
                    && *replaces != Some(0)
                    && digest_set(proof)
            }
            (
                A::Take { offer },
                R::Released {
                    row,
                    grant_revision,
                    text,
                    expires_at,
                },
            ) => {
                let longest = jiff::SignedDuration::from_secs(ASSISTANT_MEMORY_RELEASE_SECONDS);
                row.valid(now)
                    && row.space == offer.space
                    && row.fact == offer.fact
                    && row.revision == offer.expected
                    && *grant_revision > row.read_revision
                    && body(text)
                    && *expires_at > now
                    && expires_at.duration_since(now) <= longest
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantMemorySourceKind {
    Personal,
    /// Single records released to selected devices.
    Shared,
    /// Read-only facts of a project.
    Project,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantMemorySourceResidence {
    Host,
    Device,
    Remote,
}

/// Where one shown space lives and in which state the host found it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryProfileSource {
    pub space: String,
    pub kind: AssistantMemorySourceKind,
    pub residence: AssistantMemorySourceResidence,
    pub online: bool,
    pub writable: bool,
    /// None if the host does not know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<bool>,
    /// Last time the host read this source. None if it does not know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<Timestamp>,
}

/// Configured model route of the conversation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryProcessor {
    pub provider: String,
    pub model: String,
    /// Whether text leaves the host for this model. None if it does not know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<bool>,
}

impl AssistantMemoryProcessor {
    /// None for a route whose names cannot be shown safely and completely.
    #[must_use]
    pub fn shown(provider: &str, model: &str, remote: Option<bool>) -> Option<Self> {
        let row = Self {
            provider: provider.to_owned(),
            model: model.to_owned(),
            remote,
        };
        row.valid().then_some(row)
    }

    fn valid(&self) -> bool {
        route_id(&self.provider) && route_id(&self.model)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantTranscriptResidence {
    Host,
    Device,
    /// Ends with the process.
    Transient,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryTranscript {
    pub residence: AssistantTranscriptResidence,
    /// Whether the owner's other devices see the same transcript.
    pub synced: bool,
}

/// How memory text can reach a model processor.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantMemoryDisclosure {
    None,
    /// Only through separately approved grants.
    PerApproval,
}

/// How long the host keeps the assistant's own memory spaces.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantMemoryRetention {
    /// The host could not read its policy. This does not mean no limit.
    Unknown,
    UntilDeleted,
    Days {
        days: u16,
    },
}

/// Everything about the memory of one conversation in a single visit. Hidden
/// spaces are neither named nor counted, only the reply is partial. Spaces
/// shared between assistants are not part of it and no pin limits them.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantMemoryProfileView {
    pub preset: AssistantMemoryPreset,
    pub class: AssistantConversationClass,
    /// Revision of the pin, 0 as long as there is none.
    pub revision: u64,
    pub pinned: bool,
    pub automatic_recall: bool,
    /// Whether this host can recall without being asked at all.
    pub automatic_recall_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub narrowed: Option<AssistantMemoryNarrowing>,
    /// Revision of the device's selection, 0 as long as there is none.
    pub selection_revision: u64,
    /// Effective, after the pin. Every single fact still needs its grants.
    pub read: Vec<String>,
    /// Effective, after the pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<String>,
    pub sources: Vec<AssistantMemoryProfileSource>,
    pub runtime_node: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processor: Option<AssistantMemoryProcessor>,
    pub transcript: AssistantMemoryTranscript,
    pub disclosure: AssistantMemoryDisclosure,
    pub retention: AssistantMemoryRetention,
    /// Whether the assistant learns preferences. None if unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<bool>,
    pub allowed_presets: Vec<AssistantMemoryPreset>,
    pub can_change: bool,
}

impl AssistantMemoryProfileView {
    fn valid(&self, checked_at: Timestamp) -> bool {
        let mut spaces = BTreeSet::new();
        let mut presets = BTreeSet::new();
        self.sources.len() <= MAX_SOURCES
            && self.sources.iter().all(|row| {
                name(&row.space)
                    && (row.online || !row.writable)
                    && row.verified_at.is_none_or(|time| time <= checked_at)
                    && spaces.insert(row.space.as_str())
            })
            && selection(&self.read, self.write.as_deref())
            && self
                .read
                .iter()
                .chain(&self.write)
                .all(|space| spaces.contains(space.as_str()))
            && (self.selection_revision != 0 || self.read.is_empty() && self.write.is_none())
            && self
                .narrowed
                .as_ref()
                .is_none_or(AssistantMemoryNarrowing::valid)
            && self.pinned == (self.revision > 0)
            && (!self.automatic_recall || self.automatic_recall_available)
            && self.preset.allowed_for(self.class)
            && self
                .allowed_presets
                .iter()
                .all(|preset| preset.allowed_for(self.class) && presets.insert(*preset))
            && !self.runtime_node.trim().is_empty()
            && text_safe(&self.runtime_node, MAX_NODE_ID, false)
            && self
                .processor
                .as_ref()
                .is_none_or(AssistantMemoryProcessor::valid)
            && match self.retention {
                AssistantMemoryRetention::Days { days } => (1..=MAX_RETENTION_DAYS).contains(&days),
                AssistantMemoryRetention::Unknown | AssistantMemoryRetention::UntilDeleted => true,
            }
    }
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

/// `scheme://host[:port]` in lower case and nothing else. It is compared
/// byte by byte and never rewritten.
fn origin(value: &str) -> bool {
    value.len() <= MAX_ORIGIN
        && value
            .bytes()
            .all(|c| c.is_ascii_graphic() && !c.is_ascii_uppercase())
        && value
            .strip_prefix("https://")
            .or_else(|| value.strip_prefix("http://"))
            .is_some_and(|host| {
                !host.is_empty()
                    && !host.starts_with(':')
                    && !host.contains(['/', '\\', '?', '#', '@'])
            })
}

/// Provider and model together, exactly where a processor belongs.
fn processor(named: bool, provider: Option<&str>, model: Option<&str>) -> bool {
    if named {
        provider.is_some_and(route_id) && model.is_some_and(route_id)
    } else {
        provider.is_none() && model.is_none()
    }
}

/// A read right names its exact processor, a write right has none.
fn route(right: AssistantSharedMemoryRight, provider: Option<&str>, model: Option<&str>) -> bool {
    processor(right == AssistantSharedMemoryRight::Read, provider, model)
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
    /// Some approved sources were unavailable during this overview or search,
    /// or an inspected profile uses spaces this device may not see.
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
                    AssistantMemoryAction::Overview
                        | AssistantMemoryAction::Search { .. }
                        | AssistantMemoryAction::Profile {
                            action: AssistantMemoryProfileAction::Inspect
                        }
                )
            // `writable` describes the private facts of this device only. An
            // approval has its own switch on the host.
            || request.action.writes()
                && !self.writable
                && !request.action.manages_shared()
                && !matches!(
                    &request.action,
                    AssistantMemoryAction::Rights {
                        action: AssistantMemoryGrantAction::Approve { .. }
                    } | AssistantMemoryAction::Release {
                        action: AssistantMemoryReleaseAction::Approve { .. }
                    }
                )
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
                AssistantMemoryResult::Release { result } => matches!(
                    result.as_ref(),
                    AssistantMemoryReleaseResult::Released { row, .. }
                        if row.can_save && !self.access.save
                ),
                AssistantMemoryResult::Profile { profile } => {
                    profile.can_change && !self.access.select
                        || !self.access.view
                            && profile
                                .sources
                                .iter()
                                .any(|row| row.kind == AssistantMemorySourceKind::Project)
                }
                _ => false,
            }
        {
            return Err(UiaProtocolError::Capabilities);
        }
        self.result.validate(&request.action, self.checked_at)
    }
}

fn valid_rescan_counts(scanned: u32, added: u32, existing: u32) -> bool {
    // At most 24 selections. Older entries come from a separate
    // bounded set of receipts, candidates and records.
    added <= 24 && existing <= 4096 && (scanned != 0 || (added == 0 && existing == 0))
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
            (
                A::Profile {
                    action: AssistantMemoryProfileAction::Inspect,
                },
                R::Profile { profile },
            ) => profile.valid(now),
            (
                A::Profile {
                    action: AssistantMemoryProfileAction::Select { expected, .. },
                },
                R::Changed { revision, .. },
            ) => expected.checked_add(1) == Some(*revision),
            (A::Rights { action }, R::Rights { result }) => result.valid(action, now),
            (A::Rights { action }, R::Changed { revision, .. }) => {
                action.writes() && *revision != 0
            }
            (A::Settings { action }, R::Settings { result }) => result.valid(action),
            (
                A::Settings {
                    action: AssistantMemorySettingsAction::Configure { expected, .. },
                },
                R::Changed { revision, .. },
            ) => expected.checked_add(1) == Some(*revision),
            (A::Candidates { action }, R::Candidates { result }) => result.valid(action, now),
            (A::Candidates { action }, R::Changed { revision, .. }) => {
                action.expected().and_then(|old| old.checked_add(1)) == Some(*revision)
            }
            (A::Release { action }, R::Release { result }) => result.valid(action, now),
            (A::Release { action }, R::Changed { revision, .. }) => {
                action.writes() && *revision != 0
            }
            (
                A::PreviewRescan { space, expected },
                R::RescanPreview {
                    space: preview_space,
                    expected: preview_revision,
                    provider,
                    model,
                    origin: address,
                    proof,
                },
            )
            | (
                A::PreviewBroadRescan { space, expected },
                R::BroadRescanPreview {
                    space: preview_space,
                    expected: preview_revision,
                    provider,
                    model,
                    origin: address,
                    proof,
                },
            ) => {
                preview_space == space
                    && preview_revision == expected
                    && route_id(provider)
                    && route_id(model)
                    && address.as_deref().is_none_or(origin)
                    && digest_set(proof)
            }
            (
                A::Rescan { proof, .. } | A::RescanStatus { proof },
                R::RescanPending {
                    proof: pending_proof,
                },
            ) => proof == pending_proof,
            (
                A::Rescan { .. } | A::RescanStatus { .. },
                R::Rescanned {
                    scanned,
                    added,
                    existing,
                    ..
                },
            ) => valid_rescan_counts(*scanned, *added, *existing),
            (
                A::BroadRescan { proof, .. }
                | A::BroadRescanStatus { proof }
                | A::CancelBroadRescan { proof },
                R::BroadRescanPending {
                    proof: pending_proof,
                    completed,
                    pages,
                },
            ) => proof == pending_proof && completed <= pages && *pages <= MAX_BROAD_RESCAN_PAGES,
            (
                A::BroadRescan { .. } | A::BroadRescanStatus { .. } | A::CancelBroadRescan { .. },
                R::BroadRescanned {
                    scanned,
                    added,
                    existing,
                    completed,
                    pages,
                    cancelled,
                    ..
                },
            ) => {
                valid_rescan_counts(*scanned, *added, *existing)
                    && completed <= pages
                    && *pages <= MAX_BROAD_RESCAN_PAGES
                    && if *cancelled {
                        *added == 0 && *existing == 0
                    } else {
                        completed == pages
                    }
            }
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
    fn rescanning_requires_save_access_and_the_current_sharing_revision() -> TestResult {
        let proof = ContentDigest::of(b"review");
        let preview = AssistantMemoryAction::PreviewRescan {
            space: "ideas".into(),
            expected: 4,
        };
        let rescan = AssistantMemoryAction::Rescan {
            space: "ideas".into(),
            expected: 4,
            proof,
        };
        let status = AssistantMemoryAction::RescanStatus { proof };
        let sharing = Some(NonZeroU64::MIN);
        let save = AssistantMemoryAccess {
            save: true,
            ..AssistantMemoryAccess::default()
        };
        let read = AssistantMemoryAccess {
            view: true,
            select: true,
            ..AssistantMemoryAccess::default()
        };
        for action in [&preview, &rescan, &status] {
            assert!(action.requires_spaces_v2() && action.requires_rescan());
            assert!(!action.requires_release() && !action.manages_shared());
            assert!(action.validate(sharing).is_ok());
            assert!(action.validate(None).is_err());
            assert!(save.admits(action));
            assert!(!read.admits(action));
            let encoded = serde_json::to_string(action)?;
            assert!(&serde_json::from_str::<AssistantMemoryAction>(&encoded)? == action);
        }
        assert!(!preview.writes());
        assert!(rescan.writes());
        assert!(!status.writes());
        assert_eq!(
            serde_json::to_value(&rescan)?,
            serde_json::json!({"kind":"rescan","space":"ideas","expected":4,"proof":proof})
        );
        assert!(
            serde_json::from_str::<AssistantMemoryAction>(
                r#"{"kind":"rescan","space":"ideas","expected":4}"#,
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<AssistantMemoryAction>(serde_json::json!({
                "kind":"preview_rescan","space":"ideas","expected":4,"session":"other"
            }),)
            .is_err()
        );
        for action in [
            AssistantMemoryAction::PreviewRescan {
                space: "../ideas".into(),
                expected: 4,
            },
            AssistantMemoryAction::PreviewRescan {
                space: "ideas".into(),
                expected: 0,
            },
            AssistantMemoryAction::Rescan {
                space: "ideas".into(),
                expected: 4,
                proof: empty_digest(),
            },
            AssistantMemoryAction::RescanStatus {
                proof: empty_digest(),
            },
        ] {
            assert!(action.validate(sharing).is_err());
        }
        Ok(())
    }

    #[test]
    fn a_rescan_preview_binds_the_scope_and_shows_only_a_safe_destination() {
        let action = AssistantMemoryAction::PreviewRescan {
            space: "ideas".into(),
            expected: 4,
        };
        let now = Timestamp::now();
        let proof = ContentDigest::of(b"review");
        let preview =
            |space: &str, expected, provider: &str, model: &str, origin: Option<&str>, proof| {
                AssistantMemoryResult::RescanPreview {
                    space: space.into(),
                    expected,
                    provider: provider.into(),
                    model: model.into(),
                    origin: origin.map(str::to_owned),
                    proof,
                }
            };
        let provider_managed = preview("ideas", 4, "provider", "chat-model", None, proof);
        assert!(provider_managed.validate(&action, now).is_ok());
        assert!(
            provider_managed
                .validate(&AssistantMemoryAction::RescanStatus { proof }, now)
                .is_err()
        );
        assert!(
            preview(
                "ideas",
                4,
                "provider",
                "chat/model",
                Some("https://example.com:443"),
                proof
            )
            .validate(&action, now)
            .is_ok()
        );
        for result in [
            preview("other", 4, "provider", "chat-model", None, proof),
            preview("ideas", 5, "provider", "chat-model", None, proof),
            preview("ideas", 4, " ", "chat-model", None, proof),
            preview("ideas", 4, "provider", "chat\nmodel", None, proof),
            preview(
                "ideas",
                4,
                "provider",
                "chat-model",
                Some("https://example.com/private"),
                proof,
            ),
            preview(
                "ideas",
                4,
                "provider",
                "chat-model",
                Some("https://secret@example.com"),
                proof,
            ),
            preview("ideas", 4, "provider", "chat-model", None, empty_digest()),
        ] {
            assert!(result.validate(&action, now).is_err());
        }
    }

    #[test]
    fn rescan_receipts_are_bound_to_the_confirmation_and_candidate_limit() -> TestResult {
        let proof = ContentDigest::of(b"review");
        let rescan = AssistantMemoryAction::Rescan {
            space: "ideas".into(),
            expected: 4,
            proof,
        };
        let status = AssistantMemoryAction::RescanStatus { proof };
        let preview = AssistantMemoryAction::PreviewRescan {
            space: "ideas".into(),
            expected: 4,
        };
        let now = Timestamp::now();
        let pending = AssistantMemoryResult::RescanPending { proof };
        let other_pending = AssistantMemoryResult::RescanPending {
            proof: ContentDigest::of(b"other"),
        };
        let result = |scanned, added, existing| AssistantMemoryResult::Rescanned {
            scanned,
            skipped: 3,
            added,
            existing,
            limited: true,
        };
        for action in [&rescan, &status] {
            assert!(pending.validate(action, now).is_ok());
            assert!(other_pending.validate(action, now).is_err());
            for (scanned, added, existing, valid) in [
                (0, 0, 0, true),
                (0, 1, 0, false),
                (0, 0, 1, false),
                (1, 12, 12, true),
                (1, 24, 48, true),
                (1, 25, 0, false),
                (1, 0, u32::MAX, false),
                (1, u32::MAX, 1, false),
            ] {
                assert_eq!(
                    result(scanned, added, existing)
                        .validate(action, now)
                        .is_ok(),
                    valid
                );
            }
        }
        assert!(pending.validate(&preview, now).is_err());
        let result = result(1, 12, 12);
        assert!(result.validate(&preview, now).is_err());
        assert!(
            result
                .validate(&AssistantMemoryAction::Overview, now)
                .is_err()
        );
        let conflict = AssistantMemoryResult::Conflict {
            current_revision: Some(5),
        };
        assert!(conflict.validate(&rescan, now).is_ok());
        assert!(conflict.validate(&status, now).is_err());
        assert!(conflict.validate(&preview, now).is_err());

        let encoded = serde_json::to_string(&result)?;
        assert_eq!(
            encoded,
            r#"{"kind":"rescanned","scanned":1,"skipped":3,"added":12,"existing":12,"limited":true}"#
        );
        assert!(serde_json::from_str::<AssistantMemoryResult>(&encoded)? == result);
        Ok(())
    }

    #[test]
    fn broad_rescan_actions_require_both_extensions_and_exact_scope() -> TestResult {
        use AssistantMemoryAction as A;
        let space = "ideas".to_owned();
        let proof = ContentDigest::of(b"broad review");
        let sharing = Some(NonZeroU64::MIN);
        let save = AssistantMemoryAccess {
            save: true,
            ..AssistantMemoryAccess::default()
        };
        for (action, kind, writes) in [
            (
                A::PreviewBroadRescan {
                    space: space.clone(),
                    expected: 4,
                },
                "preview_broad_rescan",
                false,
            ),
            (
                A::BroadRescan {
                    space: space.clone(),
                    expected: 4,
                    proof,
                },
                "broad_rescan",
                true,
            ),
            (A::BroadRescanStatus { proof }, "broad_rescan_status", false),
            (A::CancelBroadRescan { proof }, "cancel_broad_rescan", true),
        ] {
            assert!(
                action.requires_spaces_v2()
                    && action.requires_rescan()
                    && action.requires_broad_rescan()
            );
            assert_eq!(action.writes(), writes);
            assert!(action.validate(sharing).is_ok());
            assert!(action.validate(None).is_err());
            assert!(save.admits(&action));
            assert!(!AssistantMemoryAccess::default().admits(&action));
            let encoded = serde_json::to_value(&action)?;
            assert_eq!(encoded["kind"], kind);
            assert!(serde_json::from_value::<A>(encoded)? == action);
        }

        for action in [
            A::PreviewBroadRescan {
                space: "../ideas".into(),
                expected: 4,
            },
            A::PreviewBroadRescan {
                space: space.clone(),
                expected: 0,
            },
            A::BroadRescan {
                space,
                expected: 4,
                proof: empty_digest(),
            },
            A::BroadRescanStatus {
                proof: empty_digest(),
            },
            A::CancelBroadRescan {
                proof: empty_digest(),
            },
        ] {
            assert!(action.validate(sharing).is_err());
        }
        assert!(!A::RescanStatus { proof }.requires_broad_rescan());
        Ok(())
    }

    #[test]
    fn broad_rescan_replies_match_the_mode_and_bound_progress() -> TestResult {
        use AssistantMemoryAction as A;
        use AssistantMemoryResult as R;
        let space = "ideas".to_owned();
        let proof = ContentDigest::of(b"broad review");
        let now = Timestamp::now();
        let preview = A::PreviewBroadRescan {
            space: space.clone(),
            expected: 4,
        };
        let quick = A::RescanStatus { proof };
        let preview_reply = |expected| R::BroadRescanPreview {
            space: space.clone(),
            expected,
            provider: "provider".into(),
            model: "model".into(),
            origin: Some("https://example.com".into()),
            proof,
        };
        assert!(preview_reply(4).validate(&preview, now).is_ok());
        assert!(preview_reply(5).validate(&preview, now).is_err());
        assert!(preview_reply(4).validate(&quick, now).is_err());
        let reply = |completed, pages, added, existing, cancelled| R::BroadRescanned {
            scanned: 1,
            skipped: 0,
            added,
            existing,
            limited: false,
            completed,
            pages,
            cancelled,
        };
        for action in [
            A::BroadRescan {
                space: space.clone(),
                expected: 4,
                proof,
            },
            A::BroadRescanStatus { proof },
            A::CancelBroadRescan { proof },
        ] {
            for (completed, pages, valid) in
                [(0, 0, true), (2, 4, true), (3, 2, false), (2, 5, false)]
            {
                let pending = R::BroadRescanPending {
                    proof,
                    completed,
                    pages,
                };
                assert_eq!(pending.validate(&action, now).is_ok(), valid);
            }
            let foreign = R::BroadRescanPending {
                proof: ContentDigest::of(b"other"),
                completed: 0,
                pages: 0,
            };
            assert!(foreign.validate(&action, now).is_err());
            for (completed, pages, added, existing, cancelled, valid) in [
                (0, 0, 0, 0, false, true),
                (4, 4, 24, 48, false, true),
                (3, 4, 0, 0, false, false),
                (5, 5, 0, 0, false, false),
                (4, 4, 25, 0, false, false),
                (3, 4, 0, 0, true, true),
                (3, 4, 1, 0, true, false),
                (3, 4, 0, 1, true, false),
                (4, 3, 0, 0, true, false),
            ] {
                assert_eq!(
                    reply(completed, pages, added, existing, cancelled)
                        .validate(&action, now)
                        .is_ok(),
                    valid
                );
            }
        }
        let receipt = reply(3, 4, 0, 0, true);
        assert!(receipt.validate(&quick, now).is_err());
        assert!(receipt.validate(&preview, now).is_err());
        let encoded = serde_json::to_value(&receipt)?;
        assert_eq!(encoded["kind"], "broad_rescanned");
        assert!(serde_json::from_value::<R>(encoded)? == receipt);
        Ok(())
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

    fn inspected(now: Timestamp) -> AssistantMemoryProfileView {
        AssistantMemoryProfileView {
            preset: AssistantMemoryPreset::CloudPersonal,
            class: AssistantConversationClass::Cloud,
            revision: 0,
            pinned: false,
            automatic_recall: false,
            automatic_recall_available: false,
            narrowed: None,
            selection_revision: 2,
            read: vec!["ideas".into()],
            write: Some("ideas".into()),
            sources: vec![AssistantMemoryProfileSource {
                space: "ideas".into(),
                kind: AssistantMemorySourceKind::Personal,
                residence: AssistantMemorySourceResidence::Host,
                online: true,
                writable: true,
                locked: None,
                verified_at: Some(now),
            }],
            runtime_node: "gateway".into(),
            processor: AssistantMemoryProcessor::shown("cloud", "large", None),
            transcript: AssistantMemoryTranscript {
                residence: AssistantTranscriptResidence::Host,
                synced: true,
            },
            disclosure: AssistantMemoryDisclosure::PerApproval,
            retention: AssistantMemoryRetention::UntilDeleted,
            capture: None,
            allowed_presets: vec![AssistantMemoryPreset::CloudPersonal],
            can_change: true,
        }
    }

    fn pin(narrowed: Option<AssistantMemoryNarrowing>) -> AssistantMemoryAction {
        AssistantMemoryAction::Profile {
            action: AssistantMemoryProfileAction::Select {
                expected: 2,
                preset: AssistantMemoryPreset::CloudPersonal,
                automatic_recall: false,
                narrowed,
            },
        }
    }

    const INSPECT: AssistantMemoryAction = AssistantMemoryAction::Profile {
        action: AssistantMemoryProfileAction::Inspect,
    };

    #[test]
    fn profile_variants_round_trip_and_need_the_extension_but_no_shared_store() -> TestResult {
        assert_eq!(
            serde_json::to_string(&INSPECT)?,
            r#"{"kind":"profile","action":{"kind":"inspect"}}"#
        );
        assert_eq!(
            serde_json::to_string(&pin(None))?,
            r#"{"kind":"profile","action":{"kind":"select","expected":2,"preset":"cloud_personal","automatic_recall":false}}"#
        );
        let narrowed = Some(AssistantMemoryNarrowing {
            read: vec!["ideas".into()],
            write: None,
        });
        let select = AssistantMemoryAccess {
            select: true,
            ..Default::default()
        };
        for (action, writes) in [(INSPECT, false), (pin(None), true), (pin(narrowed), true)] {
            let encoded = serde_json::to_string(&action)?;
            assert!(serde_json::from_str::<AssistantMemoryAction>(&encoded)? == action);
            assert!(action.requires_spaces_v2() && !action.manages_shared());
            assert_eq!(action.writes(), writes);
            assert_eq!(AssistantMemoryAccess::default().admits(&action), !writes);
            assert!(select.admits(&action));
            assert!(action.validate(NonZeroU64::new(1)).is_ok());
            assert_eq!(action.validate(None).is_ok(), !writes);
        }
        assert!(shared(Shared::Spaces).manages_shared());
        assert!(!AssistantMemoryAction::Overview.requires_spaces_v2());
        let twice = Some(AssistantMemoryNarrowing {
            read: vec!["ideas".into(), "ideas".into()],
            write: None,
        });
        assert!(pin(twice).validate(NonZeroU64::new(1)).is_err());
        let result = AssistantMemoryResult::Profile {
            profile: Box::new(inspected(Timestamp::now())),
        };
        let encoded = serde_json::to_string(&result)?;
        assert!(serde_json::from_str::<AssistantMemoryResult>(&encoded)? == result);
        // Unknown is absent and never a default value.
        for absent in ["capture", "locked", "remote", "narrowed"] {
            assert!(!encoded.contains(absent));
        }
        Ok(())
    }

    #[test]
    fn a_profile_view_names_every_source_and_stays_in_its_class() -> TestResult {
        let now = Timestamp::now();
        let later = now.checked_add(jiff::SignedDuration::from_secs(1))?;
        let valid = |change: &dyn Fn(&mut AssistantMemoryProfileView)| {
            let mut view = inspected(now);
            change(&mut view);
            AssistantMemoryResult::Profile {
                profile: Box::new(view),
            }
            .validate(&INSPECT, now)
            .is_ok()
        };
        assert!(valid(&|_| {}));
        assert!(valid(&|view| (view.revision, view.pinned) = (3, true)));
        assert!(!valid(&|view| view.pinned = true));
        assert!(!valid(&|view| view.revision = 3));
        for preset in AssistantMemoryPreset::ALL {
            let cloud = preset == AssistantMemoryPreset::CloudPersonal;
            assert_eq!(valid(&|view| view.preset = preset), cloud);
            assert_eq!(valid(&|view| view.allowed_presets = vec![preset]), cloud);
        }
        assert!(!valid(
            &|view| view.allowed_presets = vec![AssistantMemoryPreset::CloudPersonal; 2]
        ));
        assert!(!valid(&|view| view.read.push("hidden".into())));
        assert!(!valid(&|view| view.write = Some("hidden".into())));
        assert!(!valid(&|view| view.selection_revision = 0));
        assert!(!valid(&|view| view.automatic_recall = true));
        assert!(!valid(&|view| view.sources[0].verified_at = Some(later)));
        assert!(!valid(&|view| view.runtime_node = " ".into()));
        for (days, fits) in [(0, false), (1, true), (3650, true), (3651, false)] {
            assert_eq!(
                valid(&|view| view.retention = AssistantMemoryRetention::Days { days }),
                fits
            );
        }
        assert!(AssistantMemoryProcessor::shown("cloud", "hidden\u{202e}", None).is_none());
        Ok(())
    }

    #[test]
    fn a_profile_change_answers_with_the_next_revision_of_its_pin() {
        let now = Timestamp::now();
        let changed = |revision| AssistantMemoryResult::Changed {
            revision,
            replay: false,
        };
        let conflict = AssistantMemoryResult::Conflict {
            current_revision: None,
        };
        let view = AssistantMemoryResult::Profile {
            profile: Box::new(inspected(now)),
        };
        assert!(changed(3).validate(&pin(None), now).is_ok());
        assert!(changed(4).validate(&pin(None), now).is_err());
        assert!(conflict.validate(&pin(None), now).is_ok());
        assert!(view.validate(&pin(None), now).is_err());
        assert!(
            view.validate(&AssistantMemoryAction::Overview, now)
                .is_err()
        );
        assert!(changed(3).validate(&INSPECT, now).is_err());
        assert!(conflict.validate(&INSPECT, now).is_err());
    }

    type Rights = AssistantMemoryGrantAction;
    type RightsView = AssistantMemoryGrantResult;
    type GrantRight = AssistantMemoryGrantRight;

    fn rights(action: Rights) -> AssistantMemoryAction {
        AssistantMemoryAction::Rights { action }
    }

    fn offered(right: GrantRight) -> AssistantMemoryGrantOffer {
        AssistantMemoryGrantOffer {
            space: "ideas".into(),
            fact: (right != GrantRight::Write).then(|| "painting".into()),
            right,
            device: None,
            expires_at: None,
        }
    }

    fn approve(right: GrantRight) -> Rights {
        Rights::Approve {
            offer: offered(right),
            acknowledged: right.discloses(),
            proof: ContentDigest::of(b"proof"),
        }
    }

    fn proposed(right: GrantRight) -> RightsView {
        RightsView::Proposal {
            offer: offered(right),
            record_revision: (right != GrantRight::Write).then_some(2),
            shared: false,
            provider: right.discloses().then(|| "cloud".into()),
            model: right.discloses().then(|| "large".into()),
            expires_at: None,
            replaces: None,
            proof: ContentDigest::of(b"proof"),
        }
    }

    fn granted(can_grant: bool) -> RightsView {
        RightsView::List {
            can_grant,
            rows: vec![AssistantMemoryGrantRow {
                space: "ideas".into(),
                fact: Some("painting".into()),
                revision: Some(2),
                selected: true,
                held: vec![AssistantMemoryHeldRight {
                    right: GrantRight::Read,
                    revision: 4,
                    expires_at: None,
                    state: AssistantMemoryGrantState::Active,
                    provider: None,
                    model: None,
                }],
                available: vec![],
                renew: vec![],
            }],
            next_offset: None,
            devices: vec![],
            proposals: vec![],
        }
    }

    fn answered(result: RightsView, action: Rights, now: Timestamp) -> bool {
        AssistantMemoryResult::Rights {
            result: Box::new(result),
        }
        .validate(&rights(action), now)
        .is_ok()
    }

    #[test]
    fn rights_round_trip_and_need_the_extension_and_a_known_sharing_revision() -> TestResult {
        assert_eq!(
            serde_json::to_string(&rights(Rights::Propose {
                offer: offered(GrantRight::Write),
            }))?,
            r#"{"kind":"rights","action":{"kind":"propose","offer":{"space":"ideas","right":"write"}}}"#
        );
        let withdraw = || Rights::Withdraw {
            space: "ideas".into(),
            fact: Some("painting".into()),
            right: GrantRight::Read,
            expected: 4,
        };
        for (action, writes) in [
            (Rights::List { offset: 0 }, false),
            (Rights::List { offset: 16 }, false),
            (
                Rights::Propose {
                    offer: offered(GrantRight::Read),
                },
                false,
            ),
            (approve(GrantRight::Outreach), true),
            (withdraw(), true),
        ] {
            let first = action == Rights::List { offset: 0 };
            let withdrawal = matches!(action, Rights::Withdraw { .. });
            let action = rights(action);
            let encoded = serde_json::to_string(&action)?;
            assert!(serde_json::from_str::<AssistantMemoryAction>(&encoded)? == action);
            assert!(action.requires_spaces_v2() && !action.manages_shared());
            assert_eq!(action.writes(), writes);
            assert_eq!(
                AssistantMemoryAccess::default().admits(&action),
                !withdrawal
            );
            assert!(action.validate(NonZeroU64::new(1)).is_ok());
            assert_eq!(action.validate(None).is_ok(), first);
        }
        let revoke = AssistantMemoryAccess {
            revoke: true,
            ..Default::default()
        };
        assert!(revoke.admits(&rights(withdraw())));
        for result in [granted(false), proposed(GrantRight::Inference)] {
            let result = AssistantMemoryResult::Rights {
                result: Box::new(result),
            };
            let encoded = serde_json::to_string(&result)?;
            assert!(!encoded.contains("expires_at"));
            assert!(serde_json::from_str::<AssistantMemoryResult>(&encoded)? == result);
        }
        Ok(())
    }

    #[test]
    fn an_offer_names_one_exact_right_and_its_consequence() -> TestResult {
        let now = Timestamp::now();
        let valid = |action: Rights| rights(action).validate(NonZeroU64::new(1)).is_ok();
        let propose = |change: &dyn Fn(&mut AssistantMemoryGrantOffer), right| {
            let mut offer = offered(right);
            change(&mut offer);
            valid(Rights::Propose { offer })
        };
        let device = DeviceId::try_from_str("phone")?;
        assert!(propose(&|_| {}, GrantRight::Read));
        assert!(!propose(&|row| row.fact = None, GrantRight::Read));
        assert!(!propose(
            &|row| row.fact = Some("painting".into()),
            GrantRight::Write
        ));
        // The asking device keeps its own right until it is withdrawn.
        assert!(!propose(
            &|row| row.expires_at = Some(now),
            GrantRight::Read
        ));
        assert!(propose(
            &|row| (row.device, row.expires_at) = (Some(device.clone()), Some(now)),
            GrantRight::Read
        ));
        for right in [
            GrantRight::Read,
            GrantRight::Inference,
            GrantRight::Outreach,
            GrantRight::Write,
        ] {
            assert!(valid(approve(right)));
            assert!(!valid(Rights::Approve {
                offer: offered(right),
                acknowledged: !right.discloses(),
                proof: ContentDigest::of(b"proof"),
            }));
        }
        assert!(!valid(Rights::Withdraw {
            space: "ideas".into(),
            fact: Some("painting".into()),
            right: GrantRight::Read,
            expected: 0,
        }));
        Ok(())
    }

    #[test]
    fn a_proposal_repeats_the_offer_and_a_list_never_offers_an_active_right() -> TestResult {
        let now = Timestamp::now();
        let propose = |right| Rights::Propose {
            offer: offered(right),
        };
        for right in [
            GrantRight::Read,
            GrantRight::Inference,
            GrantRight::Outreach,
            GrantRight::Write,
        ] {
            assert!(answered(proposed(right), propose(right), now));
        }
        assert!(!answered(
            proposed(GrantRight::Read),
            propose(GrantRight::Inference),
            now
        ));
        let mut unnamed = proposed(GrantRight::Inference);
        if let RightsView::Proposal { model, .. } = &mut unnamed {
            *model = None;
        }
        assert!(!answered(unnamed, propose(GrantRight::Inference), now));

        let listed = |can_grant, change: &dyn Fn(&mut AssistantMemoryGrantRow)| {
            let mut list = granted(can_grant);
            if let RightsView::List { rows, .. } = &mut list {
                rows.iter_mut().for_each(change);
            }
            answered(list, Rights::List { offset: 0 }, now)
        };
        assert!(listed(false, &|_| {}));
        assert!(listed(true, &|row| row.available = vec![GrantRight::Inference]));
        assert!(!listed(false, &|row| row.available = vec![GrantRight::Inference]));
        for right in [GrantRight::Read, GrantRight::Write] {
            assert!(!listed(true, &|row| row.available = vec![right]));
            assert!(!listed(true, &|row| row.renew = vec![right]));
        }
        assert!(!listed(false, &|row| row.revision = None));
        assert!(!listed(false, &|row| row.held[0].expires_at = Some(now)));
        assert!(listed(false, &|row| {
            row.held[0].expires_at = Some(now);
            row.held[0].state = AssistantMemoryGrantState::Expired;
        }));
        assert!(!listed(false, &|row| row.held.extend_from_within(..)));
        let mut foreign = granted(false);
        if let RightsView::List { devices, .. } = &mut foreign {
            devices.push(DeviceId::try_from_str("phone")?);
        }
        assert!(!answered(foreign, Rights::List { offset: 0 }, now));
        Ok(())
    }

    #[test]
    fn an_approval_needs_no_other_change_right_but_a_withdrawal_does() -> TestResult {
        use crate::uia::{AssistantInstanceKey, AssistantScope, CoordinatorRef};
        use harw_types::{NodeId, TenantId};
        let now = Timestamp::now();
        let request = |action| -> Result<_, Box<dyn std::error::Error>> {
            Ok(AssistantMemoryRequest {
                instance: AssistantInstanceRef {
                    key: AssistantInstanceKey {
                        scope: AssistantScope {
                            issuer: NodeId::try_from_str("node-a")?,
                            issuer_key_fingerprint: [1; 32],
                            tenant: TenantId::try_from_str("personal")?,
                            user_id: "owner".into(),
                        },
                        instance_id: instance("personal")?,
                    },
                    coordinator: CoordinatorRef {
                        node: NodeId::try_from_str("node-a")?,
                        key_fingerprint: [1; 32],
                        epoch: NonZeroU64::MIN,
                    },
                },
                definition: DefinitionRef {
                    id: "personal".into(),
                    revision: NonZeroU64::MIN,
                    digest: ContentDigest::of(b"definition"),
                },
                config_revision: NonZeroU64::MIN,
                grant_revision: NonZeroU64::MIN,
                sharing_revision: Some(NonZeroU64::MIN),
                action: rights(action),
            })
        };
        let accepted = |action| -> Result<bool, Box<dyn std::error::Error>> {
            let request = request(action)?;
            let reply = AssistantMemoryReply {
                instance: request.instance.clone(),
                definition: request.definition.clone(),
                config_revision: request.config_revision,
                grant_revision: request.grant_revision,
                sharing_revision: NonZeroU64::MIN,
                checked_at: now,
                expires_at: now.checked_add(jiff::SignedDuration::from_secs(60))?,
                access: AssistantMemoryAccess::default(),
                writable: false,
                partial: false,
                result: AssistantMemoryResult::Changed {
                    revision: 5,
                    replay: false,
                },
            };
            Ok(reply.validate_for(&request).is_ok())
        };
        assert!(accepted(approve(GrantRight::Read))?);
        assert!(!accepted(Rights::Withdraw {
            space: "ideas".into(),
            fact: None,
            right: GrantRight::Write,
            expected: 4,
        })?);
        Ok(())
    }

    type Tuning = AssistantMemorySettingsAction;
    type Tuned = AssistantMemorySettingsResult;

    fn tuning(action: Tuning) -> AssistantMemoryAction {
        AssistantMemoryAction::Settings { action }
    }

    fn rules(retain: Option<u16>, review: Option<u16>) -> AssistantMemorySpaceSettings {
        AssistantMemorySpaceSettings {
            learning: AssistantMemoryLearning::Manual,
            retain_days: retain,
            review_days: review,
        }
    }

    fn tuned(result: Tuned, action: Tuning) -> bool {
        AssistantMemoryResult::Settings {
            result: Box::new(result),
        }
        .validate(&tuning(action), Timestamp::now())
        .is_ok()
    }

    #[test]
    fn settings_round_trip_and_need_the_extension_and_the_selection_right() -> TestResult {
        assert_eq!(
            serde_json::to_string(&tuning(Tuning::Preview {
                space: "ideas".into(),
                expected: 0,
                settings: rules(Some(30), None),
            }))?,
            r#"{"kind":"settings","action":{"kind":"preview","space":"ideas","expected":0,"settings":{"learning":"manual","retain_days":30}}}"#
        );
        let select = AssistantMemoryAccess {
            select: true,
            ..Default::default()
        };
        for (action, writes) in [
            (Tuning::List, false),
            (
                Tuning::Preview {
                    space: "ideas".into(),
                    expected: 0,
                    settings: rules(Some(30), Some(7)),
                },
                false,
            ),
            (
                Tuning::Configure {
                    space: "ideas".into(),
                    expected: 2,
                    settings: AssistantMemorySpaceSettings::default(),
                    proof: ContentDigest::of(b"preview"),
                },
                true,
            ),
        ] {
            let first = action == Tuning::List;
            let action = tuning(action);
            let encoded = serde_json::to_string(&action)?;
            assert!(serde_json::from_str::<AssistantMemoryAction>(&encoded)? == action);
            assert!(action.requires_spaces_v2() && !action.manages_shared());
            assert_eq!(action.writes(), writes);
            assert!(select.admits(&action));
            assert!(!AssistantMemoryAccess::default().admits(&action));
            assert!(action.validate(NonZeroU64::new(1)).is_ok());
            assert_eq!(action.validate(None).is_ok(), first);
        }
        Ok(())
    }

    /// Hashing never gives this value; it stands for a missing proof.
    fn empty_digest() -> ContentDigest {
        serde_json::from_value(serde_json::json!("0".repeat(64))).expect("a digest in text form")
    }

    #[test]
    fn settings_refuse_zero_days_unknown_fields_and_a_missing_proof() {
        let valid = |action| tuning(action).validate(NonZeroU64::new(1)).is_ok();
        for settings in [
            rules(Some(0), None),
            rules(None, Some(0)),
            rules(Some(MAX_RETENTION_DAYS + 1), None),
        ] {
            assert!(!valid(Tuning::Preview {
                space: "ideas".into(),
                expected: 0,
                settings,
            }));
        }
        assert!(!valid(Tuning::Configure {
            space: "ideas".into(),
            expected: 0,
            settings: rules(None, None),
            proof: empty_digest(),
        }));
        assert!(
            serde_json::from_str::<AssistantMemorySpaceSettings>(
                r#"{"learning":"off","keep_forever":true}"#
            )
            .is_err()
        );
        assert!(rules(Some(7), None).shortens(&rules(None, None)));
        assert!(rules(Some(7), None).shortens(&rules(Some(8), None)));
        assert!(!rules(Some(7), None).shortens(&rules(Some(7), None)));
        assert!(!rules(None, Some(1)).shortens(&rules(Some(7), None)));
    }

    #[test]
    fn a_settings_reply_belongs_to_the_exact_terms_and_its_revision() {
        let terms = || Tuning::Preview {
            space: "ideas".into(),
            expected: 3,
            settings: rules(Some(30), None),
        };
        let shown = |space: &str, revision, retain| Tuned::Preview {
            space: space.into(),
            settings: rules(retain, None),
            revision,
            removes: 4,
            proof: ContentDigest::of(b"preview"),
        };
        assert!(tuned(shown("ideas", 3, Some(30)), terms()));
        assert!(!tuned(shown("other", 3, Some(30)), terms()));
        assert!(!tuned(shown("ideas", 4, Some(30)), terms()));
        assert!(!tuned(shown("ideas", 3, Some(29)), terms()));
        assert!(!tuned(Tuned::List { rows: Vec::new() }, terms()));

        let row = AssistantMemorySettingsRow {
            space: "ideas".into(),
            shared: false,
            settings: rules(None, Some(7)),
            revision: 1,
            review_due: 1,
            review: vec!["painting".into()],
        };
        let listed = |rows| tuned(Tuned::List { rows }, Tuning::List);
        assert!(listed(vec![row.clone()]));
        assert!(!listed(vec![row.clone(), row.clone()]));
        assert!(!listed(vec![AssistantMemorySettingsRow {
            review_due: 0,
            ..row.clone()
        }]));
        assert!(!listed(vec![AssistantMemorySettingsRow {
            revision: 0,
            ..row
        }]));

        let configure = tuning(Tuning::Configure {
            space: "ideas".into(),
            expected: 3,
            settings: rules(Some(30), None),
            proof: ContentDigest::of(b"preview"),
        });
        let answer =
            |result: AssistantMemoryResult| result.validate(&configure, Timestamp::now()).is_ok();
        let changed = |revision| AssistantMemoryResult::Changed {
            revision,
            replay: false,
        };
        assert!(answer(changed(4)));
        assert!(!answer(changed(5)));
        assert!(answer(AssistantMemoryResult::Conflict {
            current_revision: None,
        }));
        assert!(!answer(AssistantMemoryResult::Conflict {
            current_revision: Some(0),
        }));
    }

    type Waiting = AssistantMemoryCandidateAction;
    type Source = AssistantMemoryCandidateSource;

    fn waiting(action: Waiting) -> AssistantMemoryAction {
        AssistantMemoryAction::Candidates { action }
    }

    fn said(role: AssistantHistoryRole) -> Source {
        Source::Message {
            item: ItemId::from_str("m1"),
            role,
        }
    }

    fn drafted(text: &str) -> AssistantMemoryCandidateDraft {
        AssistantMemoryCandidateDraft {
            fact: "tea".into(),
            text: text.into(),
            sensitivity: AssistantSensitivity::Unspecified,
            valid_until: None,
        }
    }

    fn confirmed(expected: u64, selection: u64) -> Waiting {
        Waiting::Remember {
            source: said(AssistantHistoryRole::User),
            space: "ideas".into(),
            selection,
            expected,
            draft: drafted("Green tea"),
        }
    }

    fn row(index: usize, text: &str, now: Timestamp) -> TestResultOf<AssistantMemoryCandidateRow> {
        Ok(AssistantMemoryCandidateRow {
            id: ContentDigest::of(format!("row {index}").as_bytes()),
            origin: AssistantMemoryCandidateOrigin::Message {
                item: ItemId::from_str(&"m".repeat(128)),
                role: AssistantHistoryRole::Assistant,
            },
            space: Some("s".repeat(60)),
            draft: AssistantMemoryCandidateDraft {
                fact: "f".repeat(60),
                text: text.into(),
                sensitivity: AssistantSensitivity::Unspecified,
                valid_until: Some(now),
            },
            revision: u64::MAX,
            reason: AssistantMemoryCandidateReason::Instruction,
            created: now,
            expires_at: now.checked_add(jiff::SignedDuration::from_hours(1))?,
        })
    }

    type TestResultOf<T> = Result<T, Box<dyn std::error::Error>>;

    fn receipt(index: usize, now: Timestamp) -> AssistantMemoryCandidateReceipt {
        AssistantMemoryCandidateReceipt {
            id: ContentDigest::of(format!("saved {index}").as_bytes()),
            item: Some(ItemId::from_str(&"m".repeat(128))),
            space: "s".repeat(60),
            fact: "f".repeat(60),
            revision: u64::MAX,
            automatic: false,
            at: now,
            undo: false,
        }
    }

    fn page(rows: Vec<AssistantMemoryCandidateRow>) -> AssistantMemoryCandidateResult {
        AssistantMemoryCandidateResult {
            target: Some(AssistantMemoryCandidateTarget {
                space: "ideas".into(),
                shared: false,
                selection: 3,
                learning: AssistantMemoryLearning::Manual,
                state: AssistantMemoryCandidateState::Ready,
            }),
            remembers: true,
            rows,
            next_offset: None,
            saved: Vec::new(),
        }
    }

    fn listed(result: AssistantMemoryCandidateResult, offset: u16, now: Timestamp) -> bool {
        AssistantMemoryResult::Candidates {
            result: Box::new(result),
        }
        .validate(&waiting(Waiting::List { offset }), now)
        .is_ok()
    }

    #[test]
    fn candidates_round_trip_and_need_the_extension_and_the_right_to_save() -> TestResult {
        let id = ContentDigest::of(b"candidate");
        let mut dated = drafted("Green tea");
        dated.sensitivity = AssistantSensitivity::Sensitive;
        dated.valid_until = Some(Timestamp::UNIX_EPOCH);
        for (action, writes, expected) in [
            (
                Waiting::List { offset: 0 },
                false,
                r#"{"kind":"candidates","action":{"kind":"list","offset":0}}"#.to_owned(),
            ),
            (
                Waiting::Keep {
                    source: said(AssistantHistoryRole::Assistant),
                    expected: 0,
                    draft: dated,
                },
                true,
                concat!(
                    r#"{"kind":"candidates","action":{"kind":"keep","source":"#,
                    r#"{"kind":"message","item":"m1","role":"assistant"},"expected":0,"#,
                    r#""draft":{"fact":"tea","text":"Green tea","sensitivity":"sensitive","#,
                    r#""valid_until":"1970-01-01T00:00:00Z"}}}"#
                )
                .to_owned(),
            ),
            (
                confirmed(0, 3),
                true,
                concat!(
                    r#"{"kind":"candidates","action":{"kind":"remember","source":"#,
                    r#"{"kind":"message","item":"m1","role":"user"},"space":"ideas","#,
                    r#""selection":3,"expected":0,"draft":{"fact":"tea","#,
                    r#""text":"Green tea","sensitivity":"unspecified"}}}"#
                )
                .to_owned(),
            ),
            (
                Waiting::Dismiss { id, expected: 1 },
                true,
                format!(
                    r#"{{"kind":"candidates","action":{{"kind":"dismiss","id":{},"expected":1}}}}"#,
                    serde_json::to_string(&id)?
                ),
            ),
            (
                Waiting::Undo { id, expected: 2 },
                true,
                format!(
                    r#"{{"kind":"candidates","action":{{"kind":"undo","id":{},"expected":2}}}}"#,
                    serde_json::to_string(&id)?
                ),
            ),
        ] {
            let action = waiting(action);
            assert_eq!(serde_json::to_string(&action)?, expected);
            let read: AssistantMemoryAction = serde_json::from_str(&expected)?;
            assert!(read == action);
            assert!(action.requires_spaces_v2() && !action.manages_shared());
            assert_eq!(action.writes(), writes);
            assert_eq!(action.validate(None).is_ok(), !writes);
            assert!(action.validate(NonZeroU64::new(1)).is_ok());
            let save = AssistantMemoryAccess {
                save: true,
                ..AssistantMemoryAccess::default()
            };
            let others = AssistantMemoryAccess {
                view: true,
                save: false,
                forget: true,
                select: true,
                revoke: true,
            };
            assert!(save.admits(&action) && !others.admits(&action));
        }
        Ok(())
    }

    #[test]
    fn a_candidate_names_exact_revisions_and_a_plain_bounded_text() -> TestResult {
        let sharing = NonZeroU64::new(1);
        let admitted = |action: Waiting| waiting(action).validate(sharing).is_ok();
        assert!(!admitted(Waiting::List { offset: 64 }));
        assert!(waiting(Waiting::List { offset: 6 }).validate(None).is_err());
        assert!(!admitted(confirmed(u64::MAX, 3)) && !admitted(confirmed(0, 0)));
        let id = ContentDigest::of(b"candidate");
        for expected in [0, u64::MAX] {
            assert!(!admitted(Waiting::Dismiss { id, expected }));
            assert!(!admitted(Waiting::Undo { id, expected }));
        }
        let empty = empty_digest();
        assert!(!admitted(Waiting::Dismiss {
            id: empty,
            expected: 1,
        }));
        let long = "x".repeat(ASSISTANT_MEMORY_BYTES + 1);
        for text in ["  ", "label\u{202e}hidden", "erase\u{1b}[2J", long.as_str()] {
            assert!(!admitted(Waiting::Keep {
                source: said(AssistantHistoryRole::User),
                expected: 0,
                draft: drafted(text),
            }));
        }
        let source = Source::Message {
            item: ItemId::from_str("no item"),
            role: AssistantHistoryRole::User,
        };
        assert!(!admitted(Waiting::Keep {
            source,
            expected: 0,
            draft: drafted("Green tea"),
        }));
        for extra in [
            r#"{"kind":"list","offset":0,"device":"other"}"#,
            r#"{"kind":"undo","id":"x","expected":1,"force":true}"#,
        ] {
            assert!(serde_json::from_str::<Waiting>(extra).is_err());
        }
        let plain: AssistantMemoryCandidateDraft =
            serde_json::from_str(r#"{"fact":"tea","text":"Green tea"}"#)?;
        assert!(plain == drafted("Green tea"));
        let bare: AssistantMemoryCandidateResult =
            serde_json::from_str(r#"{"remembers":false,"rows":[],"saved":[]}"#)?;
        assert!(listed(bare, 0, Timestamp::now()));
        Ok(())
    }

    #[test]
    fn a_candidate_change_answers_with_its_next_revision() {
        let id = ContentDigest::of(b"candidate");
        let changed = |revision| AssistantMemoryResult::Changed {
            revision,
            replay: false,
        };
        let now = Timestamp::now();
        let action = waiting(Waiting::Dismiss { id, expected: 4 });
        assert!(changed(5).validate(&action, now).is_ok());
        assert!(changed(4).validate(&action, now).is_err());
        assert!(changed(1).validate(&waiting(confirmed(0, 3)), now).is_ok());
        let list = waiting(Waiting::List { offset: 0 });
        assert!(changed(1).validate(&list, now).is_err());
        let conflict = |current_revision| AssistantMemoryResult::Conflict { current_revision };
        assert!(conflict(None).validate(&action, now).is_ok());
        assert!(conflict(Some(0)).validate(&action, now).is_err());
        assert!(conflict(None).validate(&list, now).is_err());
        let view = AssistantMemoryResult::Candidates {
            result: Box::new(page(Vec::new())),
        };
        assert!(view.validate(&list, now).is_ok());
        assert!(view.validate(&action, now).is_err());
    }

    #[test]
    fn a_candidate_page_is_bounded_unique_dated_and_fits_one_message() -> TestResult {
        let now = Timestamp::now();
        let text = "\"\n".repeat(ASSISTANT_MEMORY_BYTES / 2 - 1) + "\"\"";
        assert_eq!(text.len(), ASSISTANT_MEMORY_BYTES);
        let mut rows = Vec::new();
        for index in 0..ASSISTANT_MEMORY_CANDIDATE_PAGE {
            rows.push(row(index, &text, now)?);
        }
        let mut full = page(rows);
        full.next_offset = Some(12);
        full.saved = (0..ASSISTANT_MEMORY_CANDIDATE_RECEIPTS)
            .map(|index| receipt(index, now))
            .collect();
        assert!(listed(full.clone(), 6, now));
        assert!(serde_json::to_vec(&full)?.len() < 60 * 1024);
        assert!(!listed(full.clone(), 0, now));
        let edited = |edit: &dyn Fn(&mut AssistantMemoryCandidateResult)| {
            let mut page = full.clone();
            edit(&mut page);
            listed(page, 6, now)
        };
        assert!(edited(&|page| page.target = None));
        assert!(!edited(&|page| page.remembers = false));
        assert!(!edited(&|page| page.rows[1].id = page.rows[0].id));
        assert!(!edited(&|page| page.rows.truncate(5)));
        assert!(!edited(&|page| page.rows.push(page.rows[0].clone())));
        assert!(!edited(&|page| page.rows[0].revision = 0));
        assert!(!edited(&|page| page.rows[0].expires_at = now));
        assert!(!edited(&|page| page.rows[0].draft.text.push('x')));
        assert!(!edited(&|page| page.saved[1].id = page.saved[0].id));
        assert!(!edited(&|page| page.saved[0].revision = 0));
        assert!(!edited(&|page| page.saved.push(receipt(99, now))));
        assert!(!edited(&|page| {
            if let Some(target) = &mut page.target {
                target.selection = 0;
            }
        }));
        Ok(())
    }

    type Release = AssistantMemoryReleaseAction;
    type Destination = AssistantMemoryReleaseProcessor;
    type Released = AssistantMemoryReleaseResult;

    fn release(action: Release) -> AssistantMemoryAction {
        AssistantMemoryAction::Release { action }
    }

    fn remote(origin: &str) -> Destination {
        Destination::Remote {
            provider: "cloud".into(),
            model: "large".into(),
            origin: origin.into(),
            binding: ContentDigest::of(b"route"),
        }
    }

    fn wanted(processor: Destination) -> AssistantMemoryReleaseOffer {
        AssistantMemoryReleaseOffer {
            space: "ideas".into(),
            fact: "painting".into(),
            expected: 2,
            processor,
        }
    }

    fn ended(processor: Destination, expected: u64) -> Release {
        Release::Withdraw {
            space: "ideas".into(),
            fact: "painting".into(),
            processor,
            expected,
        }
    }

    fn confirmed_release(processor: Destination, acknowledged: bool) -> Release {
        Release::Approve {
            offer: wanted(processor),
            acknowledged,
            proof: ContentDigest::of(b"proof"),
        }
    }

    fn handed_over(now: Timestamp, seconds: i64) -> TestResultOf<Released> {
        Ok(Released::Released {
            row: AssistantMemoryRow {
                space: "ideas".into(),
                fact: "painting".into(),
                project: false,
                revision: 2,
                updated: now,
                can_save: false,
                read_revision: 4,
                inference_revision: None,
                outreach_revision: None,
                inference: false,
                outreach: false,
            },
            grant_revision: 5,
            text: "Blue".into(),
            expires_at: now.checked_add(jiff::SignedDuration::from_secs(seconds))?,
        })
    }

    fn release_answer(result: Released, action: Release, now: Timestamp) -> bool {
        AssistantMemoryResult::Release {
            result: Box::new(result),
        }
        .validate(&release(action), now)
        .is_ok()
    }

    #[test]
    fn a_release_has_its_own_extension_and_older_actions_keep_their_bytes() -> TestResult {
        let take = Release::Take {
            offer: wanted(Destination::OnDevice),
        };
        assert_eq!(
            serde_json::to_string(&release(take.clone()))?,
            r#"{"kind":"release","action":{"kind":"take","offer":{"space":"ideas","fact":"painting","expected":2,"processor":{"kind":"on_device"}}}}"#
        );
        let sharing = NonZeroU64::new(1);
        let origin = "https://api.example.org";
        for (action, writes, first) in [
            (Release::List { offset: 0 }, false, true),
            (Release::List { offset: 16 }, false, false),
            (
                Release::Propose {
                    offer: wanted(remote(origin)),
                },
                false,
                false,
            ),
            (confirmed_release(remote(origin), true), true, false),
            (ended(Destination::OnDevice, 5), true, false),
            (take, false, false),
        ] {
            let action = release(action);
            let encoded = serde_json::to_string(&action)?;
            assert!(serde_json::from_str::<AssistantMemoryAction>(&encoded)? == action);
            assert!(action.requires_release() && action.requires_spaces_v2());
            assert!(!action.manages_shared());
            assert_eq!(action.writes(), writes);
            assert!(action.validate(sharing).is_ok());
            assert_eq!(action.validate(None).is_ok(), first);
        }
        assert!(
            release(Release::List { offset: 1024 })
                .validate(sharing)
                .is_err()
        );
        for older in [
            AssistantMemoryAction::Overview,
            rights(Rights::List { offset: 0 }),
        ] {
            assert!(!older.requires_release());
        }
        assert_eq!(
            serde_json::to_string(&rights(Rights::Withdraw {
                space: "ideas".into(),
                fact: Some("painting".into()),
                right: GrantRight::Read,
                expected: 4,
            }))?,
            r#"{"kind":"rights","action":{"kind":"withdraw","space":"ideas","fact":"painting","right":"read","expected":4}}"#
        );
        Ok(())
    }

    #[test]
    fn a_release_names_one_plain_destination_and_its_consequence() {
        for origin in [
            "https://api.example.org",
            "http://10.0.0.2:8080",
            "http://[::1]:8080",
        ] {
            assert!(remote(origin).valid() && remote(origin).leaves_device());
        }
        for origin in [
            "",
            "https://",
            "https://:443",
            "https://api.example.org/",
            "https://api.example.org/v1",
            "https://user@api.example.org",
            "https://api.example.org?key=1",
            "https://api.example.org#part",
            "https://api.example.org\\v1",
            "https://API.example.org",
            "HTTPS://api.example.org",
            "ftp://api.example.org",
            "api.example.org",
            "https://api.example.org ",
        ] {
            assert!(!remote(origin).valid(), "{origin}");
        }
        assert!(!remote(&format!("https://{}", "a".repeat(MAX_ORIGIN))).valid());
        let mut unbound = remote("https://api.example.org");
        if let Destination::Remote { binding, .. } = &mut unbound {
            *binding = empty_digest();
        }
        assert!(!unbound.valid());

        let valid = |action: Release| release(action).validate(NonZeroU64::new(1)).is_ok();
        for processor in [Destination::OnDevice, remote("https://api.example.org")] {
            let leaves = processor.leaves_device();
            assert!(valid(confirmed_release(processor.clone(), leaves)));
            assert!(!valid(confirmed_release(processor, !leaves)));
        }
        assert!(!valid(ended(Destination::OnDevice, 0)));
        let mut unversioned = wanted(Destination::OnDevice);
        unversioned.expected = 0;
        assert!(!valid(Release::Take { offer: unversioned }));
    }

    #[test]
    fn a_released_text_belongs_to_one_revision_and_ends_soon() -> TestResult {
        let now = Timestamp::now();
        let take = |change: &dyn Fn(&mut AssistantMemoryReleaseOffer)| {
            let mut offer = wanted(Destination::OnDevice);
            change(&mut offer);
            Release::Take { offer }
        };
        let longest = ASSISTANT_MEMORY_RELEASE_SECONDS;
        assert!(release_answer(
            handed_over(now, longest)?,
            take(&|_| {}),
            now
        ));
        for seconds in [0, longest + 1] {
            assert!(!release_answer(
                handed_over(now, seconds)?,
                take(&|_| {}),
                now
            ));
        }
        for other in [
            take(&|offer| offer.expected = 3),
            take(&|offer| offer.fact = "music".into()),
            take(&|offer| offer.space = "work".into()),
            Release::Propose {
                offer: wanted(Destination::OnDevice),
            },
            Release::List { offset: 0 },
        ] {
            assert!(!release_answer(handed_over(now, 60)?, other, now));
        }
        // The read right alone never released it.
        let mut read_only = handed_over(now, 60)?;
        if let Released::Released { grant_revision, .. } = &mut read_only {
            *grant_revision = 4;
        }
        assert!(!release_answer(read_only, take(&|_| {}), now));
        let shown = AssistantMemoryResult::Release {
            result: Box::new(handed_over(now, 60)?),
        };
        let get = AssistantMemoryAction::Get {
            space: "ideas".into(),
            fact: "painting".into(),
        };
        assert!(shown.validate(&get, now).is_err());
        let changed = AssistantMemoryResult::Changed {
            revision: 5,
            replay: false,
        };
        let answered = |action| changed.validate(&release(action), now).is_ok();
        assert!(answered(confirmed_release(Destination::OnDevice, false)));
        assert!(!answered(take(&|_| {})));
        Ok(())
    }

    #[test]
    fn a_release_list_and_proposal_are_exact_unique_and_dated() {
        let now = Timestamp::now();
        let row = |processor| AssistantMemoryReleaseRow {
            offer: wanted(processor),
            project: false,
            revision: 5,
            expires_at: None,
            state: AssistantMemoryGrantState::Active,
        };
        let origin = "https://api.example.org";
        let listed = |rows, next_offset| {
            let list = Released::List {
                can_release: true,
                rows,
                next_offset,
            };
            release_answer(list, Release::List { offset: 0 }, now)
        };
        assert!(listed(Vec::new(), None));
        assert!(listed(
            vec![row(Destination::OnDevice), row(remote(origin))],
            None
        ));
        assert!(!listed(
            vec![row(remote(origin)), row(remote(origin))],
            None
        ));
        assert!(!listed(vec![row(Destination::OnDevice)], Some(1)));
        for (state, end, valid) in [
            (AssistantMemoryGrantState::Active, Some(now), false),
            (AssistantMemoryGrantState::Expired, Some(now), true),
            (AssistantMemoryGrantState::Expired, None, false),
            (AssistantMemoryGrantState::Ended, None, true),
            (AssistantMemoryGrantState::ModelChanged, None, false),
        ] {
            let mut row = row(Destination::OnDevice);
            (row.state, row.expires_at) = (state, end);
            assert_eq!(listed(vec![row], None), valid);
        }

        let proposal = |processor, expires_at, replaces| Released::Proposal {
            offer: wanted(processor),
            project: false,
            shared: false,
            expires_at,
            replaces,
            proof: ContentDigest::of(b"proof"),
        };
        let asked = || Release::Propose {
            offer: wanted(remote(origin)),
        };
        let fits = |result| release_answer(result, asked(), now);
        assert!(fits(proposal(remote(origin), None, Some(3))));
        assert!(!fits(proposal(Destination::OnDevice, None, None)));
        assert!(!fits(proposal(
            remote("https://api.example.net"),
            None,
            None
        )));
        assert!(!fits(proposal(remote(origin), Some(now), None)));
        assert!(!fits(proposal(remote(origin), None, Some(0))));
    }

    #[test]
    fn a_release_needs_the_view_right_and_a_withdrawal_the_revoke_right() {
        let none = AssistantMemoryAccess::default();
        let view = AssistantMemoryAccess { view: true, ..none };
        let revoke = AssistantMemoryAccess {
            revoke: true,
            ..none
        };
        let offer = || wanted(Destination::OnDevice);
        for (action, viewed, revoked) in [
            (Release::List { offset: 0 }, true, true),
            (Release::Propose { offer: offer() }, true, false),
            (confirmed_release(Destination::OnDevice, false), true, false),
            (Release::Take { offer: offer() }, true, false),
            (ended(Destination::OnDevice, 5), false, true),
        ] {
            let listing = matches!(action, Release::List { .. });
            let action = release(action);
            assert_eq!(none.admits(&action), listing);
            assert_eq!(view.admits(&action), viewed);
            assert_eq!(revoke.admits(&action), revoked);
        }
    }
}
