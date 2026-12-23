//! Adding, retiring or updating an assistant of the same owner. An update
//! moves an assistant to the installed content of the same definition ID. Each
//! change has its own host preview and one confirmation. The app names rows by
//! position on one page and supplies only a name and the work to end. It never
//! supplies a stored identity, a revision or a review token. The request ID of
//! a preview is the one value it keeps, so that it can ask for a lost outcome.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;
use super::persona_editor::MobilePersonaDifference;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaReader, valid_interval},
    harw_protocol::uia::{
        AssistantCapability, AssistantDefinitionChoice, AssistantInstalledDefinition,
        AssistantOpenWorkDecision, AssistantOpenWorkRow, AssistantOpenWorkState,
        AssistantPermissionsRequest, AssistantProvisioningAction, AssistantProvisioningChange,
        AssistantProvisioningPreview, AssistantProvisioningRefusal, AssistantProvisioningReply,
        AssistantProvisioningRequest, AssistantProvisioningResult, AssistantProvisioningStorage,
        AssistantProvisioningSubject, AssistantRetirementArea, AssistantRetirementInventory,
        CoordinatorRef,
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

/// An assistant whose definition is installed with other content than it uses.
/// Its position selects it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileProvisioningUpdate {
    pub assistant: MobileProvisioningAssistant,
    /// Name of the installed definition.
    pub definition: String,
    /// The assistant of this visit.
    pub own: bool,
}

/// None means that the rule is not set on that side.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileProvisioningPolicyDifference {
    pub name: String,
    pub previous: Option<String>,
    pub current: Option<String>,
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
    /// Preview the move to the installed definition.
    Update { update: u32 },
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
        /// Only for the definitions of this page.
        updates: Vec<MobileProvisioningUpdate>,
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
    ReviewUpdate {
        assistant: MobileProvisioningAssistant,
        /// True for the assistant of this visit, which must be opened again
        /// afterwards.
        own: bool,
        /// Definition ID.
        definition: String,
        from_revision: u64,
        to_revision: u64,
        persona: Vec<MobilePersonaDifference>,
        policy: Vec<MobileProvisioningPolicyDifference>,
        tools_added: Vec<String>,
        tools_removed: Vec<String>,
        /// Approvals that end and must be given again.
        disclosures_ended: u16,
        grants_ended: u16,
    },
    /// The new assistant appears after the next start of the gateway.
    Created,
    Retired,
    /// The gateway refuses the assistant until its next start.
    Updated,
    /// Carried out. The answer to a status check or a continuation does not
    /// name the change, so only an app that still knows it can name it.
    Done,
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
    /// The host does not allow this update now. The right of this device can
    /// also be older than updates. Then the command gives it again on the host.
    UpdateProtected {
        command: String,
    },
    /// This device has no right to add, retire or update assistants. The
    /// command runs only on the host and gives the right after its own preview.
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
    /// One step of adding, retiring or updating an assistant. A review is
    /// consumed even if this fails. `RefreshRequired` means that nothing was sent. After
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

/// The assistant that a change names, with its shown name.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Chosen {
    subject: AssistantProvisioningSubject,
    name: Option<String>,
    paused: bool,
}

#[cfg(feature = "onion")]
impl Chosen {
    fn shown(&self) -> MobileProvisioningAssistant {
        MobileProvisioningAssistant {
            instance_id: self.subject.instance.key.instance_id.as_str().to_owned(),
            name: self.name.clone(),
            paused: self.paused,
        }
    }
}

/// One offered move to the installed content of the same definition ID.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Update {
    chosen: Chosen,
    target: AssistantDefinitionChoice,
    /// Name of the installed definition.
    name: String,
}

/// What an answer is about, taken from the page behind its request.
#[cfg(feature = "onion")]
enum About {
    Nothing,
    One(Box<Chosen>),
    /// The assistants of the first page, for the definitions of a later one.
    Others(Vec<Chosen>),
}

#[cfg(feature = "onion")]
impl About {
    fn one(self) -> Result<Chosen, Status> {
        match self {
            Self::One(chosen) => Ok(*chosen),
            Self::Nothing | Self::Others(_) => Err(Status::Unavailable),
        }
    }
}

#[cfg(feature = "onion")]
enum Bound {
    View {
        definitions: Vec<AssistantDefinitionChoice>,
        /// A later page keeps them for its updates but does not show them.
        assistants: Vec<Chosen>,
        /// Whether this page shows the assistants, so that a step can name one.
        first: bool,
        updates: Vec<Update>,
        next: Option<u16>,
    },
    Inventory {
        chosen: Chosen,
        work: Vec<AssistantOpenWorkRow>,
    },
    Reviewed {
        change: AssistantProvisioningChange,
        review: String,
        review_until: Timestamp,
        request_id: String,
    },
}

/// The next request, and what its answer is about.
#[cfg(feature = "onion")]
struct Call {
    grant: NonZeroU64,
    right: Option<NonZeroU64>,
    until: Instant,
    action: AssistantProvisioningAction,
    about: About,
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
    ) -> Result<(AssistantProvisioningAction, About), Status> {
        use MobileProvisioningCommand as Command;
        Ok(match (self, command) {
            (
                Self::View {
                    assistants,
                    next: Some(offset),
                    ..
                },
                Command::More,
            ) => (
                AssistantProvisioningAction::Inspect { offset },
                About::Others(assistants),
            ),
            (Self::View { definitions, .. }, Command::Create { definition, name }) => {
                let change = AssistantProvisioningChange::Create {
                    definition: at(&definitions, definition)?.clone(),
                    name,
                    // The owner approves a model later on the host.
                    model: None,
                    coordinator: coordinator.clone(),
                };
                (
                    AssistantProvisioningAction::Preview { change },
                    About::Nothing,
                )
            }
            (Self::View { updates, .. }, Command::Update { update }) => {
                let Update { chosen, target, .. } = at(&updates, update)?.clone();
                let change = AssistantProvisioningChange::Migrate {
                    subject: chosen.subject.clone(),
                    target,
                };
                (
                    AssistantProvisioningAction::Preview { change },
                    About::One(Box::new(chosen)),
                )
            }
            (
                Self::View {
                    assistants,
                    first: true,
                    ..
                },
                Command::Inventory { assistant },
            ) => {
                let chosen = at(&assistants, assistant)?.clone();
                let subject = chosen.subject.clone();
                (
                    AssistantProvisioningAction::Inventory { subject },
                    About::One(Box::new(chosen)),
                )
            }
            (Self::Inventory { chosen, work }, Command::Retire { end }) => {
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
                    subject: chosen.subject.clone(),
                    open_work,
                };
                (
                    AssistantProvisioningAction::Preview { change },
                    About::One(Box::new(chosen)),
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
                About::Nothing,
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

/// Every assistant whose definition is installed here with other content, in
/// page order and with the own assistant first. A digest does not say which
/// content is newer. The host decides whether the move is possible.
#[cfg(feature = "onion")]
fn updates(
    own: &Chosen,
    assistants: &[Chosen],
    definitions: &[AssistantInstalledDefinition],
) -> Vec<Update> {
    definitions
        .iter()
        .flat_map(|row| {
            std::iter::once(own)
                .chain(assistants)
                .filter(move |chosen| {
                    let used = &chosen.subject.definition;
                    used.id == row.definition.id && used.digest != row.definition.digest
                })
                .map(move |chosen| Update {
                    chosen: chosen.clone(),
                    target: row.definition.clone(),
                    name: row.name.clone(),
                })
        })
        .collect()
}

/// The shown answer, and what a following step may name. The reply was already
/// checked against its request. `change` is the one that this request sent, and
/// `own` is the assistant of this visit, which the host does not list.
#[cfg(feature = "onion")]
fn project(
    result: AssistantProvisioningResult,
    writable: bool,
    first: bool,
    change: Option<AssistantProvisioningChange>,
    about: About,
    own: &Chosen,
    command: String,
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
            let assistants: Vec<_> = match about {
                _ if first => assistants
                    .into_iter()
                    .map(|row| Chosen {
                        subject: row.subject,
                        name: row.name,
                        paused: row.paused,
                    })
                    .collect(),
                About::Others(assistants) => assistants,
                About::Nothing | About::One(_) => Vec::new(),
            };
            let updates = updates(own, &assistants, &definitions);
            let shown = Shown::View {
                definitions: definitions
                    .iter()
                    .map(|row| MobileProvisioningDefinition {
                        id: row.definition.id.clone(),
                        name: row.name.clone(),
                        description: row.description.clone(),
                    })
                    .collect(),
                assistants: first.then(|| assistants.iter().map(Chosen::shown).collect()),
                updates: updates
                    .iter()
                    .map(|row| MobileProvisioningUpdate {
                        assistant: row.chosen.shown(),
                        definition: row.name.clone(),
                        own: row.chosen.subject.instance == own.subject.instance,
                    })
                    .collect(),
                more: next_offset.is_some(),
                last_request,
                writable,
            };
            let next = Bound::View {
                definitions: definitions.into_iter().map(|row| row.definition).collect(),
                assistants,
                first,
                updates,
                next: next_offset,
            };
            (shown, Some(next))
        }
        Host::Inventory { inventory: item } => {
            let chosen = about.one()?;
            let shown = Shown::Inventory {
                assistant: chosen.shown(),
                inventory: inventory(&item),
            };
            let next = item.complete().then_some(Bound::Inventory {
                chosen,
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
                    assistant: about.one()?.shown(),
                    end: ended(&item.open_work, open_work),
                    inventory: inventory(&item),
                },
                (
                    AssistantProvisioningChange::Migrate { .. },
                    AssistantProvisioningPreview::Migrate {
                        from,
                        to,
                        persona,
                        policy,
                        tools_added,
                        tools_removed,
                        disclosures_ended,
                        grants_ended,
                    },
                ) => {
                    let chosen = about.one()?;
                    Shown::ReviewUpdate {
                        assistant: chosen.shown(),
                        own: chosen.subject.instance == own.subject.instance,
                        definition: to.id,
                        from_revision: from.revision.get(),
                        to_revision: to.revision.get(),
                        persona: persona.into_iter().map(Into::into).collect(),
                        policy: policy
                            .into_iter()
                            .map(|row| MobileProvisioningPolicyDifference {
                                name: row.name,
                                previous: row.previous,
                                current: row.current,
                            })
                            .collect(),
                        tools_added,
                        tools_removed,
                        disclosures_ended,
                        grants_ended,
                    }
                }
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
        // Only the sent change names itself. No revision tells its kind.
        Host::Applied { .. } => {
            let shown = match change {
                Some(AssistantProvisioningChange::Create { .. }) => Shown::Created,
                Some(AssistantProvisioningChange::Retire { .. }) => Shown::Retired,
                Some(AssistantProvisioningChange::Migrate { .. }) => Shown::Updated,
                None => Shown::Done,
            };
            (shown, None)
        }
        Host::InProgress { interrupted } => (Shown::InProgress { interrupted }, None),
        Host::Unknown {} => (Shown::Unknown, None),
        Host::Refused { reason } => (
            Shown::Refused {
                reason: reason.into(),
            },
            None,
        ),
        Host::Conflict {} => (Shown::Changed, None),
        Host::Protected {} => {
            let shown = match change {
                Some(AssistantProvisioningChange::Migrate { .. }) => {
                    Shown::UpdateProtected { command }
                }
                _ => Shown::Protected,
            };
            (shown, None)
        }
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
                    about: About::Nothing,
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
                        about: About::Nothing,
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
        let (action, about) = saved
            .state
            .action(command, &self.reader.expected.coordinator)?;
        self.provisioning_answer(Call {
            grant: saved.grant,
            right: Some(saved.right),
            until: saved.until,
            action,
            about,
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
            AssistantProvisioningAction::Apply {
                change, request_id, ..
            } => (Some(change.clone()), Some(request_id.clone())),
            AssistantProvisioningAction::Status { request_id }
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
            return if asked.is_none()
                && matches!(change, Some(AssistantProvisioningChange::Create { .. }))
            {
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
        let own = Chosen {
            subject: AssistantProvisioningSubject {
                instance: self.reader.expected.clone(),
                definition: self.definition.clone(),
                config_revision: self.config_revision,
            },
            name: Some(self.verified_presentation.display_name.clone()),
            paused: false,
        };
        let (result, next) = project(
            result,
            writable,
            first,
            change,
            call.about,
            &own,
            self.provisioning_command(),
        )?;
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
    use super::super::persona_editor::{MobilePersonaField, MobilePersonaValue};
    use super::*;
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn chosen(id: &str) -> serde_json::Result<Chosen> {
        Ok(Chosen {
            subject: serde_json::from_value(json!({
                "instance": {
                    "key": {
                        "scope": {
                            "issuer": "host", "issuer_key_fingerprint": vec![1u8; 32],
                            "tenant": "tenant", "user_id": "owner",
                        },
                        "instance_id": id,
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
        let chosen = chosen("old-1")?;
        let coordinator = chosen.subject.instance.coordinator.clone();
        Bound::Inventory {
            chosen,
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
        let chosen = chosen("old-1")?;
        let coordinator = chosen.subject.instance.coordinator.clone();
        let view = |first| Bound::View {
            definitions: Vec::new(),
            assistants: vec![chosen.clone()],
            first,
            updates: Vec::new(),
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
            MobileProvisioningCommand::Update { update: 0 },
        ] {
            assert!(view(true).action(command, &coordinator).is_err());
        }
        let command = MobileProvisioningCommand::Inventory { assistant: 0 };
        assert!(view(true).action(command.clone(), &coordinator).is_ok());
        // A later page keeps the assistants but does not show them.
        assert!(view(false).action(command, &coordinator).is_err());
        Ok(())
    }

    /// Installed definitions by ID and digest byte. The assistants use
    /// `personal` with `ab`.
    fn view(rows: &[(&str, &str)]) -> serde_json::Result<AssistantProvisioningResult> {
        let definitions: Vec<_> = rows
            .iter()
            .map(|(id, digest)| {
                json!({
                    "definition": {"id": id, "digest": digest.repeat(32)}, "name": "Personal",
                })
            })
            .collect();
        serde_json::from_value(json!({
            "kind": "view", "definitions": definitions, "models": [],
        }))
    }

    fn command() -> String {
        "command".into()
    }

    type Offered = (Vec<MobileProvisioningUpdate>, Vec<Update>);

    /// The offered updates of a later page behind a first page with `old-1`.
    fn offered(rows: &[(&str, &str)]) -> Result<Offered, Box<dyn std::error::Error>> {
        let about = About::Others(vec![chosen("old-1")?]);
        let own = chosen("own-1")?;
        let (shown, next) = project(view(rows)?, true, false, None, about, &own, command())
            .map_err(|status| format!("{status:?}"))?;
        let (
            MobileProvisioningResult::View {
                assistants: None,
                updates: shown,
                ..
            },
            Some(Bound::View { updates, .. }),
        ) = (shown, next)
        else {
            return Err("no later page".into());
        };
        Ok((shown, updates))
    }

    #[test]
    fn only_other_content_of_the_same_definition_is_offered() -> TestResult {
        for rows in [[("personal", "ab")], [("other", "ef")]] {
            let (shown, updates) = offered(&rows)?;
            assert!(shown.is_empty() && updates.is_empty());
        }
        // The first page lists the assistants itself.
        let target = &chosen("old-1")?.subject;
        let mut page = serde_json::to_value(view(&[("personal", "ef")])?)?;
        page["assistants"] = json!([{"subject": target, "name": "Mira", "paused": true}]);
        let result = serde_json::from_value(page)?;
        let own = chosen("own-1")?;
        let (shown, _) = project(result, true, true, None, About::Nothing, &own, command())
            .map_err(|status| format!("{status:?}"))?;
        let MobileProvisioningResult::View {
            assistants: Some(assistants),
            updates,
            ..
        } = shown
        else {
            return Err("no first page".into());
        };
        assert_eq!(assistants, [chosen("old-1")?.shown()]);
        let rows: Vec<_> = updates
            .iter()
            .map(|row| (row.assistant.instance_id.as_str(), row.own))
            .collect();
        assert_eq!(rows, [("own-1", true), ("old-1", false)]);
        Ok(())
    }

    #[test]
    fn a_later_page_offers_the_update_of_an_assistant_from_the_first() -> TestResult {
        let (shown, updates) = offered(&[("other", "ef"), ("personal", "ef")])?;
        assert_eq!(updates.len(), 2);
        let row = shown.last().ok_or("no update")?;
        assert_eq!(row.assistant.instance_id, "old-1");
        assert_eq!(row.definition, "Personal");
        assert!(!row.own);
        Ok(())
    }

    #[test]
    fn an_update_previews_exactly_the_offered_move() -> TestResult {
        let subject = chosen("old-1")?.subject;
        let coordinator = subject.instance.coordinator.clone();
        let page = || -> Result<Bound, Box<dyn std::error::Error>> {
            Ok(Bound::View {
                definitions: Vec::new(),
                assistants: Vec::new(),
                first: false,
                updates: offered(&[("personal", "ef")])?.1,
                next: None,
            })
        };
        let command = MobileProvisioningCommand::Update { update: 1 };
        let (action, about) = page()?
            .action(command, &coordinator)
            .map_err(|status| format!("{status:?}"))?;
        let expected = serde_json::from_value(json!({
            "kind": "migrate", "subject": &subject,
            "target": {"id": "personal", "digest": "ef".repeat(32)},
        }))?;
        assert!(action == AssistantProvisioningAction::Preview { change: expected });
        let about = about.one().map_err(|status| format!("{status:?}"))?;
        assert!(about.subject == subject);
        let command = MobileProvisioningCommand::Update { update: 2 };
        assert!(page()?.action(command, &coordinator).is_err());
        Ok(())
    }

    #[test]
    fn an_update_review_shows_every_difference_and_binds_a_request() -> TestResult {
        let own = chosen("own-1")?;
        let change = serde_json::from_value(json!({
            "kind": "migrate", "subject": &own.subject,
            "target": {"id": "personal", "digest": "ef".repeat(32)},
        }))?;
        let result = serde_json::from_value(json!({
            "kind": "review", "review": "cd".repeat(32),
            "review_until": "2026-12-22T12:00:00Z",
            "preview": {
                "kind": "migrate",
                "from": {"id": "personal", "revision": 1, "digest": "ab".repeat(32)},
                "to": {"id": "personal", "revision": 2, "digest": "ef".repeat(32)},
                "persona": [{"field": "humor", "current": {"kind": "text", "text": "dry"}}],
                "policy": [{"name": "learning", "previous": "off"}],
                "tools_added": ["web_search"], "tools_removed": ["shell"],
                "disclosures_ended": 2, "grants_ended": 0,
            },
        }))?;
        let about = About::One(Box::new(own.clone()));
        let (shown, next) = project(result, true, false, Some(change), about, &own, command())
            .map_err(|status| format!("{status:?}"))?;
        assert_eq!(
            shown,
            MobileProvisioningResult::ReviewUpdate {
                assistant: own.shown(),
                own: true,
                definition: "personal".into(),
                from_revision: 1,
                to_revision: 2,
                persona: vec![MobilePersonaDifference {
                    field: MobilePersonaField::Humor,
                    language: None,
                    previous: None,
                    current: Some(MobilePersonaValue::Text { text: "dry".into() }),
                }],
                policy: vec![MobileProvisioningPolicyDifference {
                    name: "learning".into(),
                    previous: Some("off".into()),
                    current: None,
                }],
                tools_added: vec!["web_search".into()],
                tools_removed: vec!["shell".into()],
                disclosures_ended: 2,
                grants_ended: 0,
            }
        );
        let Some(Bound::Reviewed {
            change: AssistantProvisioningChange::Migrate { .. },
            request_id,
            ..
        }) = next
        else {
            return Err("no review".into());
        };
        assert!(!request_id.is_empty());
        Ok(())
    }

    /// One change of each kind.
    fn changes(own: &Chosen) -> serde_json::Result<[AssistantProvisioningChange; 3]> {
        serde_json::from_value(json!([
            {
                "kind": "create", "definition": {"id": "personal", "digest": "ab".repeat(32)},
                "name": "Mira", "coordinator": &own.subject.instance.coordinator,
            },
            {"kind": "retire", "subject": &own.subject, "open_work": []},
            {
                "kind": "migrate", "subject": &own.subject,
                "target": {"id": "personal", "digest": "ef".repeat(32)},
            },
        ]))
    }

    #[test]
    fn only_the_sent_change_names_a_finished_one() -> TestResult {
        let own = chosen("own-1")?;
        let [create, retire, migrate] = changes(&own)?;
        for (change, expected) in [
            (Some(create), MobileProvisioningResult::Created),
            (Some(retire), MobileProvisioningResult::Retired),
            (Some(migrate), MobileProvisioningResult::Updated),
            (None, MobileProvisioningResult::Done),
        ] {
            for (definition, config) in [(1, 1), (1, 3), (2, 3)] {
                let result = serde_json::from_value(json!({
                    "kind": "applied", "instance": &own.subject.instance,
                    "definition": {
                        "id": "personal", "revision": definition, "digest": "ab".repeat(32),
                    },
                    "config_revision": config, "receipt": "ef".repeat(32), "replayed": true,
                }))?;
                let about = About::Nothing;
                let (shown, next) =
                    project(result, true, false, change.clone(), about, &own, command())
                        .map_err(|status| format!("{status:?}"))?;
                assert_eq!(shown, expected);
                assert!(next.is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn only_a_protected_update_names_the_command_for_the_right() -> TestResult {
        let own = chosen("own-1")?;
        let [create, retire, migrate] = changes(&own)?;
        let update = MobileProvisioningResult::UpdateProtected { command: command() };
        for (change, expected) in [
            (Some(create), MobileProvisioningResult::Protected),
            (Some(retire), MobileProvisioningResult::Protected),
            (Some(migrate), update),
            (None, MobileProvisioningResult::Protected),
        ] {
            let result = AssistantProvisioningResult::Protected {};
            let about = About::Nothing;
            let (shown, next) = project(result, true, false, change, about, &own, command())
                .map_err(|status| format!("{status:?}"))?;
            assert_eq!(shown, expected);
            assert!(next.is_none());
        }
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
        let own = chosen("own-1")?;
        let about = About::One(Box::new(chosen("old-1")?));
        let (shown, next) = project(result, true, false, None, about, &own, command())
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
