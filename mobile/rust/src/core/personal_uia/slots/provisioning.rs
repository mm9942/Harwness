//! Adding or retiring an assistant of the same owner. Each change has its own
//! host preview and one confirmation. The app names rows by position on one
//! page and supplies only a name and the work to end. It never supplies a
//! stored identity, a revision or a review token. The request ID of a preview
//! is the one value it keeps, so that it can ask for a lost outcome.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaReader, valid_interval},
    harw_protocol::uia::{
        AssistantCapability, AssistantDefinitionChoice, AssistantOpenWorkDecision,
        AssistantOpenWorkRow, AssistantOpenWorkState, AssistantPermissionsRequest,
        AssistantProvisioningAction, AssistantProvisioningChange, AssistantProvisioningPreview,
        AssistantProvisioningRefusal, AssistantProvisioningReply, AssistantProvisioningRequest,
        AssistantProvisioningResult, AssistantProvisioningStorage, AssistantProvisioningSubject,
        AssistantRetirementArea, AssistantRetirementInventory, CoordinatorRef,
    },
    harw_types::SessionId,
    jiff::Timestamp,
    std::{
        num::NonZeroU64,
        sync::{Mutex, Weak},
        time::{Duration, Instant},
    },
};

/// Longest display of one answer without a new read.
#[cfg(feature = "onion")]
const LEASE_MILLIS: u64 = 90_000;

/// Only the conversation right counts here. The separate right to add and
/// retire assistants is known only to the host, so the first read asks for it.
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

/// What a retirement affects besides open work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileRetirementArea {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileOpenWorkState {
    Queued,
    Running,
    Waiting,
    Uncertain,
}

/// Why the host does not do it. Nothing was changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileProvisioningRefusal {
    DefinitionNotInstalled,
    NameNotAllowed,
    ModelNotOffered,
    NotPaused,
    InventoryIncomplete,
    TooManyInstances,
    NotSupported,
}

/// A definition that is installed on the host. Its position selects it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileProvisioningDefinition {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

/// Another assistant of the same owner. Its position selects it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileProvisioningAssistant {
    /// Two assistants can have the same name, so show both.
    pub instance_id: String,
    pub name: Option<String>,
    /// Only a paused assistant can be retired.
    pub paused: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileOpenWork {
    pub state: MobileOpenWorkState,
    /// The host cannot end this work. It always stays open.
    pub keep_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileRetirementCount {
    pub area: MobileRetirementArea,
    /// None means unknown, never zero.
    pub count: Option<u32>,
}

/// Everything that a retirement affects.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileRetirementInventory {
    pub open_work: Vec<MobileOpenWork>,
    /// None means unknown, never zero.
    pub open_work_total: Option<u32>,
    /// Every area once, in a fixed order.
    pub counts: Vec<MobileRetirementCount>,
    /// An incomplete inventory blocks the retirement.
    pub complete: bool,
}

/// One step. Positions belong to the page of the review.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileProvisioningCommand {
    /// The first page. Needs no review.
    Load,
    /// More installed definitions.
    More,
    /// Preview a new assistant.
    Create { definition: u32, name: String },
    /// Read everything that a retirement of this assistant affects.
    Inventory { assistant: u32 },
    /// Preview the retirement. The named work ends, all other work stays open.
    Retire { end: Vec<u32> },
    /// Send exactly the previewed change once.
    Apply,
    /// Ask for the outcome of a request. Needs no review and never acts.
    Status { request_id: String },
    /// Continue exactly the stored change of an interrupted request. Needs no
    /// review. A request in any other state is only reported.
    Resume { request_id: String },
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileProvisioningResult {
    View {
        definitions: Vec<MobileProvisioningDefinition>,
        /// None on a later page, which lists only definitions.
        assistants: Option<Vec<MobileProvisioningAssistant>>,
        more: bool,
        /// The request to check first, for example after a restart.
        last_request: Option<String>,
        /// False if the host accepts no change now.
        writable: bool,
    },
    Inventory {
        assistant: MobileProvisioningAssistant,
        inventory: MobileRetirementInventory,
    },
    ReviewCreate {
        name: String,
        definition: String,
        /// False means the first storage of the profile.
        own_storage: bool,
    },
    ReviewRetire {
        assistant: MobileProvisioningAssistant,
        inventory: MobileRetirementInventory,
        /// Positions of the open work that ends.
        end: Vec<u32>,
    },
    /// The new assistant appears after the next start of the gateway.
    Created,
    Retired,
    /// Not finished. Only `Resume` continues an interrupted change.
    InProgress {
        interrupted: bool,
    },
    /// The host does not know the request. It can still arrive.
    Unknown,
    Refused {
        reason: MobileProvisioningRefusal,
    },
    /// The state changed in the meantime. This request changed nothing.
    Changed,
    Protected,
    /// This device has no right to add or retire assistants. The command runs
    /// only on the host and gives the right after its own preview.
    RightMissing {
        command: String,
    },
}

/// Single-use state of one page.
#[derive(uniffi::Object)]
pub struct MobileProvisioningReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

/// One answer. Without the status `Ready` the result is empty.
#[derive(uniffi::Record)]
pub struct MobileProvisioningPage {
    pub status: Status,
    /// Zero for everything that offers no further step.
    pub valid_for_millis: u64,
    pub result: Option<MobileProvisioningResult>,
    pub review: Option<Arc<MobileProvisioningReview>>,
    /// The request that this answer is about. A preview already names the
    /// request of its change. Keep it, because `Unconfirmed` may have changed
    /// something and only a status check can tell.
    #[uniffi(default = None)]
    pub request_id: Option<String>,
}

impl MobileProvisioningPage {
    fn missing(status: Status) -> Self {
        Self {
            status,
            valid_for_millis: 0,
            result: None,
            review: None,
            request_id: None,
        }
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// One step of adding or retiring an assistant. A review is consumed even
    /// if this fails. `RefreshRequired` means that nothing was sent. After
    /// `Unconfirmed` the change may have been stored, so check the status of
    /// `request_id` and never repeat the change.
    pub async fn provisioning(
        &self,
        command: MobileProvisioningCommand,
        review: Option<Arc<MobileProvisioningReview>>,
    ) -> MobileProvisioningPage {
        #[cfg(feature = "onion")]
        {
            self.review_provisioning(command, review)
                .await
                .unwrap_or_else(MobileProvisioningPage::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (command, review);
            MobileProvisioningPage::missing(Status::Unsupported)
        }
    }
}

/// The revisions that every following step repeats.
#[cfg(feature = "onion")]
struct Authority {
    grant: NonZeroU64,
    right: NonZeroU64,
    until: Instant,
    state: Bound,
}

/// The assistant that a retirement names, with its shown name.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Retiree {
    subject: AssistantProvisioningSubject,
    name: Option<String>,
    paused: bool,
}

#[cfg(feature = "onion")]
impl Retiree {
    fn shown(&self) -> MobileProvisioningAssistant {
        MobileProvisioningAssistant {
            instance_id: self.subject.instance.key.instance_id.as_str().to_owned(),
            name: self.name.clone(),
            paused: self.paused,
        }
    }
}

#[cfg(feature = "onion")]
enum Bound {
    View {
        definitions: Vec<AssistantDefinitionChoice>,
        assistants: Vec<Retiree>,
        next: Option<u16>,
    },
    Inventory {
        retiree: Retiree,
        work: Vec<AssistantOpenWorkRow>,
    },
    Reviewed {
        change: AssistantProvisioningChange,
        review: String,
        review_until: Timestamp,
        request_id: String,
    },
}

/// The next request, and the assistant that it is about to retire.
#[cfg(feature = "onion")]
struct Call {
    grant: NonZeroU64,
    right: Option<NonZeroU64>,
    until: Instant,
    action: AssistantProvisioningAction,
    retiree: Option<Retiree>,
}

#[cfg(feature = "onion")]
fn at<T>(rows: &[T], index: u32) -> Result<&T, Status> {
    usize::try_from(index)
        .ok()
        .and_then(|index| rows.get(index))
        .ok_or(Status::RefreshRequired)
}

#[cfg(feature = "onion")]
impl Bound {
    /// The exact request behind a command. Only the page that offered it can
    /// give it.
    fn action(
        self,
        command: MobileProvisioningCommand,
        coordinator: &CoordinatorRef,
    ) -> Result<(AssistantProvisioningAction, Option<Retiree>), Status> {
        use MobileProvisioningCommand as Command;
        Ok(match (self, command) {
            (
                Self::View {
                    next: Some(offset), ..
                },
                Command::More,
            ) => (AssistantProvisioningAction::Inspect { offset }, None),
            (Self::View { definitions, .. }, Command::Create { definition, name }) => {
                let change = AssistantProvisioningChange::Create {
                    definition: at(&definitions, definition)?.clone(),
                    name,
                    // The owner approves a model later on the host.
                    model: None,
                    coordinator: coordinator.clone(),
                };
                (AssistantProvisioningAction::Preview { change }, None)
            }
            (Self::View { assistants, .. }, Command::Inventory { assistant }) => {
                let retiree = at(&assistants, assistant)?.clone();
                let subject = retiree.subject.clone();
                (
                    AssistantProvisioningAction::Inventory { subject },
                    Some(retiree),
                )
            }
            (Self::Inventory { retiree, work }, Command::Retire { end }) => {
                for index in &end {
                    if at(&work, *index)?.keep_only {
                        return Err(Status::Denied);
                    }
                }
                let open_work = work
                    .into_iter()
                    .enumerate()
                    .map(|(index, row)| AssistantOpenWorkDecision {
                        work: row.work,
                        keep: !end.iter().any(|end| usize::try_from(*end) == Ok(index)),
                    })
                    .collect();
                let change = AssistantProvisioningChange::Retire {
                    subject: retiree.subject.clone(),
                    open_work,
                };
                (
                    AssistantProvisioningAction::Preview { change },
                    Some(retiree),
                )
            }
            (
                Self::Reviewed {
                    change,
                    review,
                    review_until,
                    request_id,
                },
                Command::Apply,
            ) => (
                AssistantProvisioningAction::Apply {
                    change,
                    review,
                    review_until,
                    request_id,
                },
                None,
            ),
            _ => return Err(Status::RefreshRequired),
        })
    }
}

/// Every area once. An area that the host left out is unknown.
#[cfg(feature = "onion")]
fn inventory(item: &AssistantRetirementInventory) -> MobileRetirementInventory {
    MobileRetirementInventory {
        open_work: item
            .open_work
            .iter()
            .map(|row| MobileOpenWork {
                state: row.state.into(),
                keep_only: row.keep_only,
            })
            .collect(),
        open_work_total: item.open_work_total,
        counts: AssistantRetirementArea::ALL
            .into_iter()
            .map(|area| MobileRetirementCount {
                area: area.into(),
                count: item
                    .counts
                    .iter()
                    .find(|row| row.area == area)
                    .and_then(|row| row.count),
            })
            .collect(),
        complete: item.complete(),
    }
}

/// Positions of the work that a reviewed retirement ends.
#[cfg(feature = "onion")]
fn ended(rows: &[AssistantOpenWorkRow], decisions: &[AssistantOpenWorkDecision]) -> Vec<u32> {
    (0u32..)
        .zip(rows)
        .filter(|(_, row)| {
            decisions
                .iter()
                .any(|decision| decision.work == row.work && !decision.keep)
        })
        .map(|(index, _)| index)
        .collect()
}

/// The shown answer, and what a following step may name. The reply was already
/// checked against its request.
#[cfg(feature = "onion")]
fn project(
    result: AssistantProvisioningResult,
    writable: bool,
    first: bool,
    change: Option<AssistantProvisioningChange>,
    retiree: Option<Retiree>,
) -> Result<(MobileProvisioningResult, Option<Bound>), Status> {
    use AssistantProvisioningResult as Host;
    use MobileProvisioningResult as Shown;
    Ok(match result {
        Host::View {
            definitions,
            next_offset,
            assistants,
            last_request,
            ..
        } => {
            let assistants: Vec<_> = assistants
                .into_iter()
                .map(|row| Retiree {
                    subject: row.subject,
                    name: row.name,
                    paused: row.paused,
                })
                .collect();
            let shown = Shown::View {
                definitions: definitions
                    .iter()
                    .map(|row| MobileProvisioningDefinition {
                        id: row.definition.id.clone(),
                        name: row.name.clone(),
                        description: row.description.clone(),
                    })
                    .collect(),
                assistants: first.then(|| assistants.iter().map(Retiree::shown).collect()),
                more: next_offset.is_some(),
                last_request,
                writable,
            };
            let next = Bound::View {
                definitions: definitions.into_iter().map(|row| row.definition).collect(),
                assistants,
                next: next_offset,
            };
            (shown, Some(next))
        }
        Host::Inventory { inventory: item } => {
            let retiree = retiree.ok_or(Status::Unavailable)?;
            let shown = Shown::Inventory {
                assistant: retiree.shown(),
                inventory: inventory(&item),
            };
            let next = item.complete().then_some(Bound::Inventory {
                retiree,
                work: item.open_work,
            });
            (shown, next)
        }
        Host::Review {
            review,
            review_until,
            preview,
        } => {
            let change = change.ok_or(Status::Unavailable)?;
            let shown = match (&change, *preview) {
                (
                    AssistantProvisioningChange::Create { .. },
                    AssistantProvisioningPreview::Create {
                        definition,
                        name,
                        storage,
                        ..
                    },
                ) => Shown::ReviewCreate {
                    name,
                    definition: definition.id,
                    own_storage: storage == AssistantProvisioningStorage::Independent,
                },
                (
                    AssistantProvisioningChange::Retire { open_work, .. },
                    AssistantProvisioningPreview::Retire { inventory: item },
                ) => Shown::ReviewRetire {
                    assistant: retiree.ok_or(Status::Unavailable)?.shown(),
                    end: ended(&item.open_work, open_work),
                    inventory: inventory(&item),
                },
                _ => return Err(Status::Unavailable),
            };
            let next = Bound::Reviewed {
                change,
                review,
                review_until,
                // Made once for this preview and never again.
                request_id: SessionId::new().as_str().to_owned(),
            };
            (shown, Some(next))
        }
        // A new assistant starts with its first configuration.
        Host::Applied {
            config_revision, ..
        } if config_revision == NonZeroU64::MIN => (Shown::Created, None),
        Host::Applied { .. } => (Shown::Retired, None),
        Host::InProgress { interrupted } => (Shown::InProgress { interrupted }, None),
        Host::Unknown {} => (Shown::Unknown, None),
        Host::Refused { reason } => (
            Shown::Refused {
                reason: reason.into(),
            },
            None,
        ),
        Host::Conflict {} => (Shown::Changed, None),
        Host::Protected {} => (Shown::Protected, None),
    })
}

/// A failed read without an answer. The permission read just before already
/// ended the view of a withdrawn grant, so a refusal is about the separate
/// right. The owner may have given that again since a bound page was read, so
/// only a new view can tell.
#[cfg(feature = "onion")]
fn refused(
    status: Status,
    bound: bool,
    command: String,
) -> Result<MobileProvisioningResult, Status> {
    match status {
        Status::Revoked if bound => Ok(MobileProvisioningResult::Changed),
        Status::Revoked => Ok(MobileProvisioningResult::RightMissing { command }),
        // Refused before the request, so the host does not have the function.
        Status::Denied => Err(Status::Unsupported),
        _ => Err(status),
    }
}

/// The host can still refuse after it stored the change.
#[cfg(feature = "onion")]
fn lost(status: Status) -> Status {
    match status {
        Status::Revoked | Status::Denied | Status::Busy => Status::Unconfirmed,
        status => status,
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    async fn review_provisioning(
        &self,
        command: MobileProvisioningCommand,
        reviewed: Option<Arc<MobileProvisioningReview>>,
    ) -> Result<MobileProvisioningPage, Status> {
        use MobileProvisioningCommand as Command;
        let started = Instant::now();
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let Some(review) = reviewed else {
            let (action, resumes) = match command {
                Command::Load => (AssistantProvisioningAction::Inspect { offset: 0 }, None),
                Command::Status { request_id } => {
                    (AssistantProvisioningAction::Status { request_id }, None)
                }
                Command::Resume { request_id } => (
                    AssistantProvisioningAction::Status {
                        request_id: request_id.clone(),
                    },
                    Some(request_id),
                ),
                _ => return Err(Status::RefreshRequired),
            };
            let (grant, until) = self.provisioning_grant(started).await?;
            let (page, right) = self
                .provisioning_answer(Call {
                    grant,
                    right: None,
                    until,
                    action,
                    retiree: None,
                })
                .await?;
            let interrupted = matches!(
                page.result,
                Some(MobileProvisioningResult::InProgress { interrupted: true })
            );
            // The status names the right that the continuation is bound to.
            return match (resumes, right) {
                (Some(request_id), Some(right)) if interrupted => self
                    .provisioning_answer(Call {
                        grant,
                        right: Some(right),
                        until,
                        action: AssistantProvisioningAction::Resume { request_id },
                        retiree: None,
                    })
                    .await
                    .map(|(page, _)| page),
                _ => Ok(page),
            };
        };
        if !review.reader.ptr_eq(&Arc::downgrade(&self.reader)) {
            return Err(Status::RefreshRequired);
        }
        // Single use. Taken before any suspension.
        let saved = review
            .page
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .filter(|saved| started < saved.until)
            .ok_or(Status::RefreshRequired)?;
        let (action, retiree) = saved
            .state
            .action(command, &self.reader.expected.coordinator)?;
        self.provisioning_answer(Call {
            grant: saved.grant,
            right: Some(saved.right),
            until: saved.until,
            action,
            retiree,
        })
        .await
        .map(|(page, _)| page)
    }

    /// The current chat grant and how long an answer under it may be used.
    async fn provisioning_grant(&self, started: Instant) -> Result<(NonZeroU64, Instant), Status> {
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
        if !permissions
            .capabilities
            .contains(&AssistantCapability::ReadConversation)
        {
            return Err(Status::Denied);
        }
        let budget =
            valid_interval(permissions.checked_at, permissions.expires_at).min(LEASE_MILLIS);
        Ok((
            permissions.grant_revision,
            started + Duration::from_millis(budget),
        ))
    }

    /// One exchange and the revision of the right behind its answer. It is
    /// never repeated here.
    async fn provisioning_answer(
        &self,
        call: Call,
    ) -> Result<(MobileProvisioningPage, Option<NonZeroU64>), Status> {
        let started = Instant::now();
        let writing = call.action.writes();
        let first = matches!(
            call.action,
            AssistantProvisioningAction::Inspect { offset: 0 }
        );
        let (change, asked) = match &call.action {
            AssistantProvisioningAction::Preview { change } => (Some(change.clone()), None),
            AssistantProvisioningAction::Apply { request_id, .. }
            | AssistantProvisioningAction::Status { request_id }
            | AssistantProvisioningAction::Resume { request_id } => {
                (None, Some(request_id.clone()))
            }
            _ => (None, None),
        };
        let request = AssistantProvisioningRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision: call.grant,
            provisioning_revision: call.right,
            action: call.action,
        };
        if request.validate().is_err() {
            // A chosen name is the only free input of a preview.
            return if matches!(change, Some(AssistantProvisioningChange::Create { .. })) {
                Ok((
                    MobileProvisioningPage {
                        result: Some(MobileProvisioningResult::Refused {
                            reason: MobileProvisioningRefusal::NameNotAllowed,
                        }),
                        ..MobileProvisioningPage::missing(Status::Ready)
                    },
                    None,
                ))
            } else {
                Err(Status::Denied)
            };
        }
        let answered = self
            .exchange_provisioning(request, (writing, Some(call.until)))
            .await;
        let AssistantProvisioningReply {
            grant_revision,
            provisioning_revision,
            checked_at,
            expires_at,
            writable,
            result,
            ..
        } = match answered {
            Ok(reply) => reply,
            // Keeps the request ID, so the outcome can still be checked.
            Err(status) if writing => {
                return Ok((
                    MobileProvisioningPage {
                        request_id: asked,
                        ..MobileProvisioningPage::missing(lost(status))
                    },
                    None,
                ));
            }
            Err(status) => {
                let result = refused(status, call.right.is_some(), self.provisioning_command())?;
                return Ok((
                    MobileProvisioningPage {
                        result: Some(result),
                        request_id: asked,
                        ..MobileProvisioningPage::missing(Status::Ready)
                    },
                    None,
                ));
            }
        };
        let (result, next) = project(result, writable, first, change, call.retiree)?;
        let mut page = MobileProvisioningPage {
            result: Some(result),
            request_id: asked,
            ..MobileProvisioningPage::missing(Status::Ready)
        };
        let Some(state) = next else {
            // A verified outcome stays valid even if the page expired.
            return Ok((page, Some(provisioning_revision)));
        };
        let expires = match &state {
            Bound::Reviewed {
                review_until,
                request_id,
                ..
            } => {
                page.request_id = Some(request_id.clone());
                expires_at.min(*review_until)
            }
            _ => expires_at,
        };
        let valid = valid_interval(checked_at, expires).min(LEASE_MILLIS);
        let until = started + Duration::from_millis(valid);
        if Instant::now() >= until || !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        page.valid_for_millis = valid;
        page.review = Some(Arc::new(MobileProvisioningReview {
            reader: Arc::downgrade(&self.reader),
            page: Mutex::new(Some(Authority {
                grant: grant_revision,
                right: provisioning_revision,
                until,
                state,
            })),
        }));
        Ok((page, Some(provisioning_revision)))
    }

    /// Runs on the host only. It is shown and never executed here.
    fn provisioning_command(&self) -> String {
        format!(
            "harw uia provisioning --device {} --access allow",
            self.reader.local.node_id().as_str()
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

#[cfg(feature = "onion")]
projection!(
    AssistantRetirementArea,
    MobileRetirementArea,
    DeviceGrants,
    PeerGrants,
    Groups,
    Triggers,
    Outreach,
    Defense,
    Shared,
    Exports,
    Recovery
);
#[cfg(feature = "onion")]
projection!(
    AssistantOpenWorkState,
    MobileOpenWorkState,
    Queued,
    Running,
    Waiting,
    Uncertain
);
#[cfg(feature = "onion")]
projection!(
    AssistantProvisioningRefusal,
    MobileProvisioningRefusal,
    DefinitionNotInstalled,
    NameNotAllowed,
    ModelNotOffered,
    NotPaused,
    InventoryIncomplete,
    TooManyInstances,
    NotSupported
);

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn retiree() -> serde_json::Result<Retiree> {
        Ok(Retiree {
            subject: serde_json::from_value(json!({
                "instance": {
                    "key": {
                        "scope": {
                            "issuer": "host", "issuer_key_fingerprint": vec![1u8; 32],
                            "tenant": "tenant", "user_id": "owner",
                        },
                        "instance_id": "old-1",
                    },
                    "coordinator": {
                        "node": "host", "key_fingerprint": vec![1u8; 32], "epoch": 1,
                    },
                },
                "definition": {"id": "personal", "revision": 1, "digest": "ab".repeat(32)},
                "config_revision": 2,
            }))?,
            name: Some("Mira".into()),
            paused: true,
        })
    }

    fn work() -> serde_json::Result<Vec<AssistantOpenWorkRow>> {
        serde_json::from_value(json!([
            {"work": "work-1", "state": "running"},
            {"work": "work-2", "state": "queued"},
            {"work": "work-3", "state": "uncertain", "keep_only": true},
        ]))
    }

    fn retire(end: Vec<u32>) -> Result<AssistantProvisioningAction, Box<dyn std::error::Error>> {
        let retiree = retiree()?;
        let coordinator = retiree.subject.instance.coordinator.clone();
        Bound::Inventory {
            retiree,
            work: work()?,
        }
        .action(MobileProvisioningCommand::Retire { end }, &coordinator)
        .map(|(action, _)| action)
        .map_err(|status| format!("{status:?}").into())
    }

    #[test]
    fn only_the_named_work_ends_and_all_other_work_stays_open() -> TestResult {
        let AssistantProvisioningAction::Preview {
            change: AssistantProvisioningChange::Retire { open_work, .. },
        } = retire(vec![1])?
        else {
            return Err("no retirement".into());
        };
        let keep: Vec<_> = open_work.iter().map(|row| row.keep).collect();
        assert_eq!(keep, [true, false, true]);
        assert_eq!(ended(&work()?, &open_work), [1]);
        Ok(())
    }

    #[test]
    fn work_that_only_stays_open_and_unknown_positions_are_refused() {
        assert!(retire(vec![2]).is_err());
        assert!(retire(vec![3]).is_err());
    }

    #[test]
    fn a_page_accepts_only_the_steps_it_offered() -> TestResult {
        let retiree = retiree()?;
        let coordinator = retiree.subject.instance.coordinator.clone();
        let view = || Bound::View {
            definitions: Vec::new(),
            assistants: vec![retiree.clone()],
            next: None,
        };
        for command in [
            MobileProvisioningCommand::Apply,
            MobileProvisioningCommand::More,
            MobileProvisioningCommand::Retire { end: Vec::new() },
            MobileProvisioningCommand::Create {
                definition: 0,
                name: "Mira".into(),
            },
            MobileProvisioningCommand::Inventory { assistant: 1 },
        ] {
            assert!(view().action(command, &coordinator).is_err());
        }
        let command = MobileProvisioningCommand::Inventory { assistant: 0 };
        assert!(view().action(command, &coordinator).is_ok());
        Ok(())
    }

    #[test]
    fn a_missing_area_is_unknown_and_offers_no_retirement() -> TestResult {
        let result = serde_json::from_value(json!({
            "kind": "inventory",
            "inventory": {
                "open_work": [], "open_work_total": 0,
                "counts": [{"area": "groups", "count": 0}],
            },
        }))?;
        let (shown, next) = project(result, true, false, None, Some(retiree()?))
            .map_err(|status| format!("{status:?}"))?;
        assert!(next.is_none());
        let MobileProvisioningResult::Inventory { inventory, .. } = shown else {
            return Err("no inventory".into());
        };
        assert!(!inventory.complete);
        assert_eq!(inventory.counts.len(), AssistantRetirementArea::ALL.len());
        for row in inventory.counts {
            let expected = (row.area == MobileRetirementArea::Groups).then_some(0);
            assert_eq!(row.count, expected, "{:?}", row.area);
        }
        Ok(())
    }

    #[test]
    fn a_refused_write_is_open_and_a_refused_read_names_the_right() {
        assert_eq!(lost(Status::Revoked), Status::Unconfirmed);
        assert_eq!(lost(Status::RefreshRequired), Status::RefreshRequired);
        let command = || "command".to_owned();
        assert_eq!(
            refused(Status::Revoked, false, command()),
            Ok(MobileProvisioningResult::RightMissing { command: command() })
        );
        assert_eq!(
            refused(Status::Revoked, true, command()),
            Ok(MobileProvisioningResult::Changed)
        );
        assert_eq!(
            refused(Status::Unavailable, false, command()),
            Err(Status::Unavailable)
        );
    }
}

#[cfg(all(test, not(feature = "onion")))]
#[tokio::test]
async fn provisioning_cannot_fall_back_to_an_ordinary_chat() {
    let visit = MobilePersonalUiaVisit {};
    let page = visit
        .provisioning(MobileProvisioningCommand::Load, None)
        .await;
    assert_eq!(page.status, Status::Unsupported);
    assert!(page.result.is_none() && page.review.is_none());
}
