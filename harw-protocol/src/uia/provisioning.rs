//! Create, retire or migrate one personal assistant after an exact review. No
//! path, key, prompt, definition source, device or tool right can cross this
//! boundary, and only an installed definition can be named. The header names
//! the assistant whose authorized device speaks, and the change names what it
//! changes. A page can be short, because the carrier limits its bytes.
//!
//! An update is on offer when a listed definition has the ID of an assistant
//! and another digest than its `subject.definition`. This includes the speaking
//! assistant, which `assistants` never lists. The client knows its instance,
//! definition and revision from its own selection.

use std::num::NonZeroU64;

use harw_types::ContentDigest;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantCapability, AssistantInstanceRef, AssistantModelChoice, CoordinatorRef, DefinitionRef,
    MAX_ASSISTANT_MODEL_CHOICES, MAX_PROFILE_ASSISTANTS, UiaProtocolError, activity_work_id,
    capabilities::tool_name,
    is_safe_display_name,
    persona_editor::{AssistantPersonaDifference, differences_valid, fresh, page, token},
    safe_text, scope_id,
    submit_wire::valid_request_id,
};

pub const ASSISTANT_DEFINITIONS_PAGE: usize = 16;
/// Open work that one retirement can decide about.
pub const ASSISTANT_RETIREMENT_WORK: usize = 64;
const MAX_DEFINITIONS: u16 = 128;
const MAX_TOOLS_CHANGED: usize = 64;
const MAX_POLICY: usize = 32;
const MAX_RIGHTS: usize = 13;
const MAX_LABEL_CHARS: usize = 96;
const MAX_POLICY_CHARS: usize = 256;
const MAX_DESCRIPTION_CHARS: usize = 240;

/// The exact state of the assistant to change, as last read.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantProvisioningSubject {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
}

/// Another assistant of the same owner that a change can name. Only a paused
/// one can retire.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantProvisioningTarget {
    pub subject: AssistantProvisioningSubject,
    /// None means that the host has no name to show, which is not an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub paused: bool,
}

/// An installed definition by its content, without a revision of an instance.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefinitionChoice {
    pub id: String,
    pub digest: ContentDigest,
}

impl AssistantDefinitionChoice {
    fn valid(&self) -> bool {
        scope_id(&self.id)
    }

    fn names(&self, definition: &DefinitionRef) -> bool {
        self.id == definition.id && self.digest == definition.digest
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantInstalledDefinition {
    pub definition: AssistantDefinitionChoice,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl AssistantInstalledDefinition {
    fn valid(&self) -> bool {
        self.definition.valid()
            && is_safe_display_name(&self.name)
            && self
                .description
                .as_deref()
                .is_none_or(|text| safe_text(text, MAX_DESCRIPTION_CHARS))
    }
}

/// What happens to one piece of open work. `keep` records it as left open.
/// Otherwise the retirement settles it by a cancellation.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantOpenWorkDecision {
    pub work: String,
    pub keep: bool,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantProvisioningChange {
    /// The new assistant gives no device a chat or work grant.
    Create {
        definition: AssistantDefinitionChoice,
        name: String,
        /// None means that no model route is set. The owner approves it later
        /// on the host.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<AssistantModelChoice>,
        coordinator: CoordinatorRef,
    },
    Retire {
        subject: AssistantProvisioningSubject,
        open_work: Vec<AssistantOpenWorkDecision>,
    },
    /// Move to the installed content of the same definition ID. The running
    /// gateway refuses the assistant afterwards until its next start.
    Migrate {
        subject: AssistantProvisioningSubject,
        target: AssistantDefinitionChoice,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantProvisioningAction {
    Inspect {
        offset: u16,
    },
    /// Everything that a retirement of this assistant would affect.
    Inventory {
        subject: AssistantProvisioningSubject,
    },
    Preview {
        change: AssistantProvisioningChange,
    },
    Apply {
        change: AssistantProvisioningChange,
        review: String,
        review_until: Timestamp,
        request_id: String,
    },
    /// Resolve an unknown outcome without acting again.
    Status {
        request_id: String,
    },
    /// Continue exactly the stored, already confirmed change. Never starts a
    /// new one.
    Resume {
        request_id: String,
    },
}

impl AssistantProvisioningAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. } | Self::Resume { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantProvisioningRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Revision of the separate, local provisioning right. Obtain it with the
    /// first inspection, then bind it to everything except a status lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provisioning_revision: Option<NonZeroU64>,
    pub action: AssistantProvisioningAction,
}

impl AssistantProvisioningRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantProvisioningAction as A;
        self.instance.validate()?;
        self.definition.validate()?;
        let bound = self.provisioning_revision.is_some();
        let valid = match &self.action {
            A::Inspect { offset } => *offset < MAX_DEFINITIONS && (*offset == 0 || bound),
            A::Inventory { subject } => bound && self.reaches(subject),
            A::Preview { change } => bound && self.change_valid(change),
            A::Apply {
                change,
                review,
                request_id,
                ..
            } => {
                bound && self.change_valid(change) && token(review) && valid_request_id(request_id)
            }
            A::Status { request_id } => valid_request_id(request_id),
            A::Resume { request_id } => bound && valid_request_id(request_id),
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }

    /// Only assistants of the same owner on the same coordinator.
    fn same_owner(&self, instance: &AssistantInstanceRef) -> bool {
        instance.validate().is_ok()
            && instance.key.scope == self.instance.key.scope
            && instance.coordinator == self.instance.coordinator
    }

    fn reaches(&self, subject: &AssistantProvisioningSubject) -> bool {
        self.same_owner(&subject.instance) && subject.definition.validate().is_ok()
    }

    fn change_valid(&self, change: &AssistantProvisioningChange) -> bool {
        use AssistantProvisioningChange as C;
        match change {
            C::Create {
                definition,
                name,
                model,
                coordinator,
            } => {
                definition.valid()
                    && is_safe_display_name(name)
                    && model
                        .as_ref()
                        .is_none_or(|choice| choice.validate().is_ok())
                    && *coordinator == self.instance.coordinator
            }
            C::Retire { subject, open_work } => {
                self.reaches(subject)
                    && open_work.len() <= ASSISTANT_RETIREMENT_WORK
                    && open_work.iter().enumerate().all(|(i, row)| {
                        activity_work_id(&row.work)
                            && !open_work[..i].iter().any(|other| other.work == row.work)
                    })
            }
            C::Migrate { subject, target } => {
                self.reaches(subject)
                    && target.valid()
                    && target.id == subject.definition.id
                    && target.digest != subject.definition.digest
                    && subject.definition.revision.checked_add(1).is_some()
                    && subject.config_revision.checked_add(1).is_some()
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantRetirementArea {
    DeviceGrants,
    PeerGrants,
    Groups,
    Triggers,
    Outreach,
    Defense,
    Shared,
    Exports,
    Recovery,
}

impl AssistantRetirementArea {
    pub const ALL: [Self; 9] = [
        Self::DeviceGrants,
        Self::PeerGrants,
        Self::Groups,
        Self::Triggers,
        Self::Outreach,
        Self::Defense,
        Self::Shared,
        Self::Exports,
        Self::Recovery,
    ];
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantRetirementCount {
    pub area: AssistantRetirementArea,
    /// None means that the host could not read this area, which is not zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantOpenWorkState {
    Queued,
    Running,
    Waiting,
    Uncertain,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantOpenWorkRow {
    pub work: String,
    pub state: AssistantOpenWorkState,
    /// This host cannot end the work, so the owner can only leave it open.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_only: bool,
}

impl AssistantOpenWorkRow {
    /// Whether a decision can name this work. A host leaves other work out and
    /// reports the real total, which keeps the inventory incomplete.
    #[must_use]
    pub fn representable(&self) -> bool {
        activity_work_id(&self.work)
    }
}

/// An incomplete inventory blocks a retirement.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantRetirementInventory {
    pub open_work: Vec<AssistantOpenWorkRow>,
    /// None means that the host could not count the open work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_work_total: Option<u32>,
    pub counts: Vec<AssistantRetirementCount>,
}

impl AssistantRetirementInventory {
    /// Whether every area was read and all open work is listed.
    #[must_use]
    pub fn complete(&self) -> bool {
        AssistantRetirementArea::ALL.iter().all(|area| {
            self.counts
                .iter()
                .any(|row| row.area == *area && row.count.is_some())
        }) && self
            .open_work_total
            .is_some_and(|total| usize::try_from(total) == Ok(self.open_work.len()))
    }

    fn valid(&self) -> bool {
        self.open_work.len() <= ASSISTANT_RETIREMENT_WORK
            && self.open_work.iter().enumerate().all(|(i, row)| {
                row.representable()
                    && !self.open_work[..i]
                        .iter()
                        .any(|other| other.work == row.work)
            })
            && self.counts.len() <= AssistantRetirementArea::ALL.len()
            && self
                .counts
                .iter()
                .enumerate()
                .all(|(i, row)| !self.counts[..i].iter().any(|other| other.area == row.area))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantProvisioningStorage {
    Primary,
    Independent,
}

/// One changed setting of a definition. `name` is a stable machine label. A
/// client translates the labels that it knows and shows another one as text.
///
/// The row `previous_definition` with no previous value and `unknown` as the
/// current one means that the host no longer has the old content, so it cannot
/// show the differences. Unknown never means unchanged.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPolicyDifference {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
}

impl AssistantPolicyDifference {
    fn valid(&self) -> bool {
        safe_text(&self.name, MAX_LABEL_CHARS)
            && self.previous != self.current
            && [&self.previous, &self.current]
                .into_iter()
                .flatten()
                .all(|text| safe_text(text, MAX_POLICY_CHARS))
    }
}

fn tools_valid(names: &[String]) -> bool {
    names.len() <= MAX_TOOLS_CHANGED
        && names
            .iter()
            .enumerate()
            .all(|(i, name)| tool_name(name) && !names[..i].contains(name))
}

/// The exact effect of a change. The tool lists and rights inform the owner.
/// They come from the installed definition and never from the request.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantProvisioningPreview {
    /// The new assistant appears only after the next start of the gateway.
    /// That holds for every creation and has no field, so each client says it.
    Create {
        definition: AssistantDefinitionChoice,
        name: String,
        /// None means that no model route is set. The owner approves it later
        /// on the host.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<AssistantModelChoice>,
        storage: AssistantProvisioningStorage,
        rights: Vec<AssistantCapability>,
    },
    Retire {
        inventory: AssistantRetirementInventory,
    },
    Migrate {
        from: DefinitionRef,
        to: DefinitionRef,
        persona: Vec<AssistantPersonaDifference>,
        policy: Vec<AssistantPolicyDifference>,
        tools_added: Vec<String>,
        tools_removed: Vec<String>,
        /// Disclosures and grants that need a new approval afterwards.
        disclosures_ended: u16,
        grants_ended: u16,
    },
}

impl AssistantProvisioningPreview {
    fn answers(&self, change: &AssistantProvisioningChange) -> bool {
        use AssistantProvisioningChange as C;
        match (change, self) {
            (
                C::Create {
                    definition,
                    name,
                    model,
                    ..
                },
                Self::Create {
                    definition: shown_definition,
                    name: shown_name,
                    model: shown_model,
                    rights,
                    ..
                },
            ) => {
                shown_definition == definition
                    && shown_name == name
                    && shown_model == model
                    && rights.len() <= MAX_RIGHTS
                    && rights
                        .iter()
                        .enumerate()
                        .all(|(i, right)| !rights[..i].contains(right))
            }
            (C::Retire { open_work, .. }, Self::Retire { inventory }) => {
                // Both lists are unique, so equal lengths make this exact.
                inventory.valid()
                    && inventory.complete()
                    && inventory.open_work.len() == open_work.len()
                    && inventory.open_work.iter().all(|row| {
                        open_work.iter().any(|decision| {
                            decision.work == row.work && (decision.keep || !row.keep_only)
                        })
                    })
            }
            (
                C::Migrate { subject, target },
                Self::Migrate {
                    from,
                    to,
                    persona,
                    policy,
                    tools_added,
                    tools_removed,
                    ..
                },
            ) => {
                *from == subject.definition
                    && migrated(subject, target, to)
                    && differences_valid(persona)
                    && policy.len() <= MAX_POLICY
                    && policy.iter().enumerate().all(|(i, row)| {
                        row.valid() && !policy[..i].iter().any(|other| other.name == row.name)
                    })
                    && tools_valid(tools_added)
                    && tools_valid(tools_removed)
            }
            _ => false,
        }
    }
}

/// The definition reference that follows exactly one migration.
fn migrated(
    subject: &AssistantProvisioningSubject,
    target: &AssistantDefinitionChoice,
    to: &DefinitionRef,
) -> bool {
    target.names(to) && subject.definition.revision.checked_add(1) == Some(to.revision)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantProvisioningRefusal {
    DefinitionNotInstalled,
    NameNotAllowed,
    ModelNotOffered,
    /// Only a paused assistant can retire.
    NotPaused,
    InventoryIncomplete,
    TooManyInstances,
    NotSupported,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantProvisioningResult {
    View {
        definitions: Vec<AssistantInstalledDefinition>,
        /// The only models that a creation can name.
        models: Vec<AssistantModelChoice>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
        /// Only on the first page. The speaking assistant is not listed,
        /// because it is active and cannot retire itself.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        assistants: Vec<AssistantProvisioningTarget>,
        /// The stored request of this device to check first: the newest
        /// unfinished one, otherwise the newest.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_request: Option<String>,
    },
    Inventory {
        inventory: AssistantRetirementInventory,
    },
    Review {
        review: String,
        review_until: Timestamp,
        preview: Box<AssistantProvisioningPreview>,
    },
    /// The finished change and the state of the assistant after it. The answer
    /// to `Status` or `Resume` does not name the kind of the change, and no
    /// revision tells it. A client remembers the kind that it sent, and
    /// otherwise it only says that the change is done.
    Applied {
        instance: Box<AssistantInstanceRef>,
        definition: DefinitionRef,
        config_revision: NonZeroU64,
        receipt: ContentDigest,
        /// The host found the stored outcome of this request ID and did not
        /// act again.
        replayed: bool,
    },
    /// Not finished. This is never reported as complete.
    InProgress {
        /// Nothing works on it now, for example after a restart of the host.
        /// Only `Resume` continues it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        interrupted: bool,
    },
    /// The host has no such request. This says nothing about a later arrival.
    Unknown {},
    Refused {
        reason: AssistantProvisioningRefusal,
    },
    Conflict {},
    /// This device may read but not write here. As the answer to a `Migrate`,
    /// its right can also be older than updates and does not cover them. The
    /// owner then gives it again on the server with
    /// `harw uia provisioning --device <ID> --access allow`.
    Protected {},
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantProvisioningReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub provisioning_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantProvisioningResult,
}

impl AssistantProvisioningReply {
    pub fn validate_for(
        &self,
        request: &AssistantProvisioningRequest,
    ) -> Result<(), UiaProtocolError> {
        use AssistantProvisioningAction as A;
        use AssistantProvisioningResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || request
                .provisioning_revision
                .is_some_and(|revision| revision != self.provisioning_revision)
            || !fresh(self.checked_at, self.expires_at)
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (
                A::Inspect { offset },
                R::View {
                    definitions,
                    models,
                    next_offset,
                    assistants,
                    last_request,
                },
            ) => {
                page(
                    *offset,
                    definitions.len(),
                    *next_offset,
                    ASSISTANT_DEFINITIONS_PAGE,
                    MAX_DEFINITIONS,
                ) && definitions.iter().enumerate().all(|(i, row)| {
                    row.valid()
                        && !definitions[..i]
                            .iter()
                            .any(|other| other.definition.id == row.definition.id)
                }) && models.len() <= MAX_ASSISTANT_MODEL_CHOICES
                    && models.iter().enumerate().all(|(i, choice)| {
                        choice.validate().is_ok() && !models[..i].contains(choice)
                    })
                    && (*offset == 0 || (assistants.is_empty() && last_request.is_none()))
                    && targets_valid(request, assistants)
                    && last_request.as_deref().is_none_or(valid_request_id)
            }
            (A::Inventory { .. }, R::Inventory { inventory }) => inventory.valid(),
            (
                A::Preview { change },
                R::Review {
                    review,
                    review_until,
                    preview,
                },
            ) => {
                self.writable
                    && token(review)
                    && fresh(self.checked_at, *review_until)
                    && *review_until <= self.expires_at
                    && preview.answers(change)
            }
            (
                A::Apply {
                    change,
                    review_until,
                    ..
                },
                R::Applied {
                    instance,
                    definition,
                    config_revision,
                    replayed,
                    ..
                },
            ) => {
                self.writable
                    && request.same_owner(instance)
                    && produced(request, change, instance, definition, *config_revision)
                    && (*replayed || fresh(self.checked_at, *review_until))
            }
            (
                A::Status { .. } | A::Resume { .. },
                R::Applied {
                    instance,
                    definition,
                    replayed,
                    ..
                },
            ) => *replayed && request.same_owner(instance) && definition.validate().is_ok(),
            // A stored change can also have ended without an effect.
            (
                A::Apply { .. } | A::Status { .. } | A::Resume { .. },
                R::InProgress { .. } | R::Refused { .. } | R::Conflict {},
            )
            | (A::Status { .. } | A::Resume { .. }, R::Unknown {})
            | (A::Preview { .. } | A::Inventory { .. }, R::Conflict {})
            | (A::Preview { .. }, R::Refused { .. })
            | (A::Preview { .. } | A::Apply { .. } | A::Resume { .. }, R::Protected {}) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

/// Other assistants of the same owner, each once.
fn targets_valid(
    request: &AssistantProvisioningRequest,
    targets: &[AssistantProvisioningTarget],
) -> bool {
    targets.len() <= MAX_PROFILE_ASSISTANTS
        && targets.iter().enumerate().all(|(i, row)| {
            let key = &row.subject.instance.key;
            request.reaches(&row.subject)
                && *key != request.instance.key
                && row.name.as_deref().is_none_or(is_safe_display_name)
                && !targets[..i]
                    .iter()
                    .any(|other| other.subject.instance.key == *key)
        })
}

/// Whether the reported state is the outcome of exactly this change.
fn produced(
    request: &AssistantProvisioningRequest,
    change: &AssistantProvisioningChange,
    instance: &AssistantInstanceRef,
    definition: &DefinitionRef,
    config_revision: NonZeroU64,
) -> bool {
    use AssistantProvisioningChange as C;
    match change {
        C::Create {
            definition: chosen, ..
        } => {
            instance.key.instance_id != request.instance.key.instance_id
                && chosen.names(definition)
                && definition.revision == NonZeroU64::MIN
        }
        C::Retire { subject, .. } => {
            *instance == subject.instance
                && *definition == subject.definition
                && config_revision > subject.config_revision
        }
        C::Migrate { subject, target } => {
            *instance == subject.instance
                && migrated(subject, target, definition)
                && config_revision > subject.config_revision
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use serde_json::{Value, json};

    fn instance(id: &str) -> Value {
        json!({
            "key": {
                "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                          "tenant":"tenant","user_id":"member"},
                "instance_id":id
            },
            "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
        })
    }

    fn definition(revision: u64, digest: &str) -> Value {
        json!({"id":"personal","revision":revision,"digest":digest.repeat(32)})
    }

    fn choice(digest: &str) -> Value {
        json!({"id":"personal","digest":digest.repeat(32)})
    }

    fn request(action: Value) -> Value {
        json!({
            "instance":instance("assistant-1"),"definition":definition(1, "ab"),
            "config_revision":5,"grant_revision":2,"provisioning_revision":3,"action":action
        })
    }

    fn reply(result: Value) -> Value {
        json!({
            "instance":instance("assistant-1"),"definition":definition(1, "ab"),
            "config_revision":5,"grant_revision":2,"provisioning_revision":3,
            "checked_at":"2026-01-02T10:00:00Z","expires_at":"2026-01-02T10:01:30Z",
            "writable":true,"result":result
        })
    }

    fn subject() -> Value {
        json!({"instance":instance("assistant-2"),"definition":definition(4, "cd"),
               "config_revision":8})
    }

    fn create() -> Value {
        json!({"kind":"create","definition":choice("ab"),"name":"Mira",
               "model":{"provider":"provider","model":"model"},
               "coordinator":instance("assistant-1")["coordinator"]})
    }

    fn retire() -> Value {
        json!({"kind":"retire","subject":subject(),
               "open_work":[{"work":"work-1","keep":true},{"work":"work-2","keep":false}]})
    }

    fn migrate() -> Value {
        json!({"kind":"migrate","subject":subject(),"target":choice("ef")})
    }

    fn preview(change: Value) -> Value {
        request(json!({"kind":"preview","change":change}))
    }

    fn apply(change: Value) -> Value {
        request(json!({
            "kind":"apply","change":change,"review":"cd".repeat(32),
            "review_until":"2026-01-02T10:01:00Z","request_id":"request-1"
        }))
    }

    fn review(preview: Value) -> Value {
        reply(json!({"kind":"review","review":"cd".repeat(32),
                     "review_until":"2026-01-02T10:01:00Z","preview":preview}))
    }

    fn created() -> Value {
        json!({"kind":"create","definition":choice("ab"),"name":"Mira",
               "model":{"provider":"provider","model":"model"},"storage":"primary",
               "rights":["discover","read_conversation"]})
    }

    fn inventory() -> Value {
        let counts: Vec<Value> = AssistantRetirementArea::ALL
            .into_iter()
            .map(|area| json!({"area":area,"count":0}))
            .collect();
        json!({
            "open_work":[{"work":"work-1","state":"running"},{"work":"work-2","state":"queued"}],
            "open_work_total":2,"counts":counts
        })
    }

    fn moved() -> Value {
        json!({
            "kind":"migrate","from":definition(4, "cd"),"to":definition(5, "ef"),
            "persona":[{"field":"humor","current":{"kind":"text","text":"dry"}}],
            "policy":[{"name":"learning","previous":"off"}],
            "tools_added":["files.read"],"tools_removed":[],
            "disclosures_ended":1,"grants_ended":2
        })
    }

    fn applied(id: &str, definition: Value, config_revision: u64, replayed: bool) -> Value {
        reply(json!({
            "kind":"applied","instance":instance(id),"definition":definition,
            "config_revision":config_revision,"receipt":"a1".repeat(32),"replayed":replayed
        }))
    }

    fn status() -> Value {
        request(json!({"kind":"status","request_id":"request-1"}))
    }

    fn resume() -> Value {
        request(json!({"kind":"resume","request_id":"request-1"}))
    }

    fn valid(request: Value) -> TestResult<bool> {
        let request: AssistantProvisioningRequest =
            serde_json::from_value(request).map_err(ctx("request"))?;
        Ok(request.validate().is_ok())
    }

    fn accepts(request: Value, reply: Value) -> TestResult<bool> {
        let request: AssistantProvisioningRequest =
            serde_json::from_value(request).map_err(ctx("request"))?;
        let reply: AssistantProvisioningReply =
            serde_json::from_value(reply).map_err(ctx("reply"))?;
        Ok(reply.validate_for(&request).is_ok())
    }

    #[test]
    fn messages_round_trip_with_their_exact_bytes() -> TestResult {
        let mut first = request(json!({"kind":"inspect","offset":0}));
        if let Some(fields) = first.as_object_mut() {
            fields.remove("provisioning_revision");
        }
        for (sent, answer) in [
            (
                first,
                reply(json!({
                    "kind":"view","next_offset":1,
                    "definitions":[{"definition":choice("ab"),"name":"Personal",
                                    "description":"Reviewed"}],
                    "models":[{"provider":"provider","model":"model"}]
                })),
            ),
            (
                request(json!({"kind":"inventory","subject":subject()})),
                reply(json!({"kind":"inventory","inventory":inventory()})),
            ),
            (preview(create()), review(created())),
            (
                preview(retire()),
                review(json!({"kind":"retire","inventory":inventory()})),
            ),
            (preview(migrate()), review(moved())),
            (
                apply(migrate()),
                applied("assistant-2", definition(5, "ef"), 9, false),
            ),
            (
                request(json!({"kind":"inspect","offset":0})),
                reply(json!({
                    "kind":"view","definitions":[],"models":[],
                    "assistants":[{"subject":subject(),"name":"Mira","paused":true},
                                  {"subject":{"instance":instance("assistant-3"),
                                              "definition":definition(1, "ab"),
                                              "config_revision":1},"paused":false}],
                    "last_request":"request-1"
                })),
            ),
            (status(), reply(json!({"kind":"in_progress"}))),
            (
                resume(),
                reply(json!({"kind":"in_progress","interrupted":true})),
            ),
            (status(), reply(json!({"kind":"unknown"}))),
            (
                apply(retire()),
                reply(json!({"kind":"refused","reason":"not_paused"})),
            ),
        ] {
            let typed: AssistantProvisioningRequest =
                serde_json::from_value(sent.clone()).map_err(ctx("request"))?;
            assert_eq!(
                serde_json::to_value(&typed).map_err(ctx("encode request"))?,
                sent
            );
            let bound: AssistantProvisioningReply =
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
    fn a_reply_is_bound_to_its_exact_selection_and_time() -> TestResult {
        assert!(accepts(preview(create()), review(created()))?);
        let mut foreign = review(created());
        foreign["instance"] = instance("assistant-3");
        assert!(!accepts(preview(create()), foreign)?);
        for (field, value) in [
            ("definition", definition(2, "ab")),
            ("config_revision", json!(6)),
            ("grant_revision", json!(3)),
            ("provisioning_revision", json!(4)),
            ("expires_at", json!("2026-01-02T10:01:31Z")),
            ("writable", json!(false)),
        ] {
            let mut other = review(created());
            other[field] = value;
            assert!(!accepts(preview(create()), other)?, "{field}");
        }
        Ok(())
    }

    #[test]
    fn unknown_keys_are_refused_even_in_an_empty_variant() {
        let decoded =
            |value: Value| serde_json::from_value::<AssistantProvisioningRequest>(value).is_ok();
        assert!(decoded(apply(create())));
        let mut top = apply(create());
        top["actor"] = json!("owner");
        assert!(!decoded(top));
        let mut action = apply(create());
        action["action"]["path"] = json!("x");
        assert!(!decoded(action));
        let mut change = apply(create());
        change["action"]["change"]["prompt"] = json!("x");
        assert!(!decoded(change));
        assert!(
            serde_json::from_value::<AssistantProvisioningReply>(reply(
                json!({"kind":"in_progress","complete":true})
            ))
            .is_err()
        );
    }

    #[test]
    fn a_change_needs_the_local_right_an_exact_review_and_a_request_id() -> TestResult {
        for change in [create(), retire(), migrate()] {
            assert!(valid(apply(change.clone()))?);
            for (field, value) in [
                ("review", json!("CD".repeat(32))),
                ("request_id", json!("")),
            ] {
                let mut wrong = apply(change.clone());
                wrong["action"][field] = value;
                assert!(!valid(wrong)?);
            }
            let mut unbound = preview(change);
            if let Some(fields) = unbound.as_object_mut() {
                fields.remove("provisioning_revision");
            }
            assert!(!valid(unbound)?);
        }
        let mut missing = apply(create());
        if let Some(action) = missing["action"].as_object_mut() {
            action.remove("request_id");
        }
        assert!(serde_json::from_value::<AssistantProvisioningRequest>(missing).is_err());
        let mut later = request(json!({"kind":"inspect","offset":16}));
        assert!(valid(later.clone())?);
        if let Some(fields) = later.as_object_mut() {
            fields.remove("provisioning_revision");
        }
        assert!(!valid(later)?);
        Ok(())
    }

    #[test]
    fn a_change_stays_with_its_owner_coordinator_and_definition() -> TestResult {
        for mut change in [retire(), migrate()] {
            let mut foreign = change.clone();
            foreign["subject"]["instance"]["key"]["scope"]["user_id"] = json!("other");
            assert!(!valid(preview(foreign))?);
            change["subject"]["instance"]["coordinator"]["epoch"] = json!(2);
            assert!(!valid(preview(change))?);
        }
        let mut elsewhere = create();
        elsewhere["coordinator"]["node"] = json!("other");
        assert!(!valid(preview(elsewhere))?);
        let mut other = migrate();
        other["target"]["id"] = json!("other");
        assert!(!valid(preview(other))?);
        let mut same = migrate();
        same["target"] = choice("cd");
        assert!(!valid(preview(same))?);
        let mut last = migrate();
        last["subject"]["definition"]["revision"] = json!(u64::MAX);
        assert!(!valid(preview(last))?);
        let mut twice = retire();
        twice["open_work"][1]["work"] = json!("work-1");
        assert!(!valid(preview(twice))?);
        Ok(())
    }

    #[test]
    fn a_preview_shows_exactly_the_requested_change() -> TestResult {
        for (field, value) in [
            ("name", json!("Other")),
            ("definition", choice("ef")),
            ("model", json!({"provider":"provider","model":"other"})),
            ("rights", json!(["discover", "discover"])),
        ] {
            let mut wrong = created();
            wrong[field] = value;
            assert!(!accepts(preview(create()), review(wrong))?, "{field}");
        }
        assert!(!accepts(preview(create()), review(moved()))?);
        for (field, value) in [
            ("from", definition(3, "cd")),
            ("to", definition(6, "ef")),
            ("to", definition(5, "cd")),
            ("tools_added", json!(["a b"])),
            ("tools_removed", json!(["a", "a"])),
            ("policy", json!([{"name":"learning"}])),
        ] {
            let mut wrong = moved();
            wrong[field] = value;
            assert!(!accepts(preview(migrate()), review(wrong))?, "{field}");
        }
        Ok(())
    }

    #[test]
    fn an_incomplete_inventory_or_a_missing_decision_blocks_retirement() -> TestResult {
        let shown = |inventory: Value| review(json!({"kind":"retire","inventory":inventory}));
        assert!(accepts(preview(retire()), shown(inventory()))?);
        let mut unread = inventory();
        unread["counts"][3] = json!({"area":"triggers"});
        assert!(!accepts(preview(retire()), shown(unread.clone()))?);
        // The unreadable area can still be shown, so the owner can see it.
        let read = request(json!({"kind":"inventory","subject":subject()}));
        assert!(accepts(
            read.clone(),
            reply(json!({"kind":"inventory","inventory":unread}))
        )?);
        for (field, value) in [
            ("open_work_total", json!(3)),
            ("open_work_total", Value::Null),
            ("counts", json!([])),
        ] {
            let mut wrong = inventory();
            wrong[field] = value;
            assert!(!accepts(preview(retire()), shown(wrong))?, "{field}");
        }
        let mut undecided = retire();
        undecided["open_work"] = json!([{"work":"work-1","keep":true}]);
        assert!(!accepts(preview(undecided), shown(inventory()))?);
        let mut other = retire();
        other["open_work"][1]["work"] = json!("work-3");
        assert!(!accepts(preview(other), shown(inventory()))?);
        let mut twice = inventory();
        twice["open_work"][1]["work"] = json!("work-1");
        assert!(!accepts(
            read,
            reply(json!({"kind":"inventory","inventory":twice}))
        )?);
        Ok(())
    }

    #[test]
    fn an_applied_change_reports_only_its_own_outcome() -> TestResult {
        let fresh = |id: &str| applied(id, definition(1, "ab"), 1, false);
        assert!(accepts(apply(create()), fresh("assistant-9"))?);
        assert!(!accepts(apply(create()), fresh("assistant-1"))?);
        assert!(!accepts(
            apply(create()),
            applied("assistant-9", definition(2, "ab"), 1, false)
        )?);
        let retired = |revision: u64| applied("assistant-2", definition(4, "cd"), revision, false);
        assert!(accepts(apply(retire()), retired(9))?);
        assert!(!accepts(apply(retire()), retired(8))?);
        assert!(!accepts(
            apply(retire()),
            applied("assistant-3", definition(4, "cd"), 9, false)
        )?);
        assert!(!accepts(
            apply(migrate()),
            applied("assistant-2", definition(6, "ef"), 9, false)
        )?);
        let mut stale = apply(retire());
        stale["action"]["review_until"] = json!("2026-01-02T09:59:00Z");
        assert!(!accepts(stale.clone(), retired(9))?);
        assert!(accepts(
            stale,
            applied("assistant-2", definition(4, "cd"), 9, true)
        )?);
        Ok(())
    }

    #[test]
    fn a_status_reports_a_stored_outcome_or_an_open_one() -> TestResult {
        let stored = |replayed| applied("assistant-2", definition(4, "cd"), 9, replayed);
        assert!(accepts(status(), stored(true))?);
        assert!(!accepts(status(), stored(false))?);
        let mut foreign = stored(true);
        foreign["result"]["instance"]["key"]["scope"]["tenant"] = json!("other");
        assert!(!accepts(status(), foreign)?);
        assert!(accepts(
            apply(create()),
            reply(json!({"kind":"in_progress"}))
        )?);
        assert!(!accepts(
            preview(create()),
            reply(json!({"kind":"in_progress"}))
        )?);
        assert!(!accepts(apply(create()), reply(json!({"kind":"unknown"})))?);
        for ended in [
            json!({"kind":"conflict"}),
            json!({"kind":"refused","reason":"too_many_instances"}),
            json!({"kind":"in_progress","interrupted":true}),
        ] {
            assert!(accepts(status(), reply(ended.clone()))?);
            assert!(accepts(resume(), reply(ended))?);
        }
        assert!(!accepts(status(), reply(json!({"kind":"protected"})))?);
        assert!(accepts(resume(), reply(json!({"kind":"protected"})))?);
        Ok(())
    }

    #[test]
    fn a_resume_needs_the_local_right_and_reports_only_a_stored_outcome() -> TestResult {
        assert!(valid(resume())?);
        let mut unbound = resume();
        if let Some(fields) = unbound.as_object_mut() {
            fields.remove("provisioning_revision");
        }
        assert!(!valid(unbound)?);
        let mut unnamed = resume();
        unnamed["action"]["request_id"] = json!("");
        assert!(!valid(unnamed)?);
        let typed: AssistantProvisioningRequest =
            serde_json::from_value(resume()).map_err(ctx("request"))?;
        assert!(typed.action.writes());
        let stored = |replayed| applied("assistant-2", definition(4, "cd"), 9, replayed);
        assert!(accepts(resume(), stored(true))?);
        assert!(!accepts(resume(), stored(false))?);
        assert!(accepts(resume(), reply(json!({"kind":"unknown"})))?);
        Ok(())
    }

    #[test]
    fn work_that_the_host_cannot_end_can_only_stay_open() -> TestResult {
        let mut bound = inventory();
        bound["open_work"][1]["keep_only"] = json!(true);
        let shown = review(json!({"kind":"retire","inventory":bound}));
        // The fixture decides to end exactly this work.
        assert!(!accepts(preview(retire()), shown.clone())?);
        let mut kept = retire();
        kept["open_work"][1]["keep"] = json!(true);
        assert!(accepts(preview(kept), shown)?);
        Ok(())
    }

    #[test]
    fn a_view_lists_only_other_assistants_of_this_owner_once() -> TestResult {
        let view = |rows: Value| {
            reply(json!({
                "kind":"view","definitions":[],"models":[],
                "assistants":rows,"last_request":"request-1"
            }))
        };
        let row = || json!({"subject":subject(),"name":"Mira","paused":true});
        let inspect = || request(json!({"kind":"inspect","offset":0}));
        assert!(accepts(inspect(), view(json!([row()])))?);
        assert!(!accepts(inspect(), view(json!([row(), row()])))?);
        let mut foreign = row();
        foreign["subject"]["instance"]["key"]["scope"]["user_id"] = json!("other");
        assert!(!accepts(inspect(), view(json!([foreign])))?);
        let mut speaking = row();
        speaking["subject"]["instance"] = instance("assistant-1");
        assert!(!accepts(inspect(), view(json!([speaking])))?);
        let mut unsafe_name = row();
        unsafe_name["name"] = json!("Bad\u{202e}");
        assert!(!accepts(inspect(), view(json!([unsafe_name])))?);
        assert!(!accepts(
            request(json!({"kind":"inspect","offset":16})),
            view(json!([row()]))
        )?);
        // A view without the later fields still decodes.
        assert!(accepts(
            inspect(),
            reply(json!({"kind":"view","definitions":[],"models":[]}))
        )?);
        Ok(())
    }

    #[test]
    fn definition_pages_are_bounded_and_unique() -> TestResult {
        let inspect = || request(json!({"kind":"inspect","offset":0}));
        let view = |count: usize, next: Option<u16>| {
            let rows: Vec<Value> = (0..count)
                .map(|i| {
                    json!({"definition":{"id":format!("d{i}"),"digest":"ab".repeat(32)},
                           "name":"Personal"})
                })
                .collect();
            let mut view = json!({"kind":"view","definitions":rows,"models":[]});
            if let Some(next) = next {
                view["next_offset"] = json!(next);
            }
            reply(view)
        };
        assert!(accepts(inspect(), view(16, Some(16)))?);
        assert!(!accepts(inspect(), view(17, None))?);
        assert!(!accepts(inspect(), view(2, Some(3)))?);
        let mut twice = view(2, None);
        twice["result"]["definitions"][1]["definition"]["id"] = json!("d0");
        assert!(!accepts(inspect(), twice)?);
        assert!(!valid(request(
            json!({"kind":"inspect","offset":MAX_DEFINITIONS})
        ))?);
        Ok(())
    }
}
