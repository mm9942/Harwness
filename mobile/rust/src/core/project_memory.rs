//! Projects with their own memory on the connected host: create them, read
//! their settings and change them.
//!
//! The host decides on every call. A change is sent at most once: an error
//! means that it was not sent or that the host refused it, and everything else
//! that leaves its outcome open is `Unknown`. A change that needs the owner's
//! consent comes back as a [`MobileProjectConfirmation`] and takes effect only
//! when the app passes that value back after a tap.
//!
//! Only the host's own assistant is addressed here. Personal assistants follow
//! with package PM-C, and deleting chats together with a memory is not offered.

use std::future::Future;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use harw_protocol::PortError;
use harw_protocol::project_memory as wire;

use super::{Link, MobileCore, session_error};
use crate::MobileError;

/// The host may visit 50,000 entries before it answers a creation.
const CHANGE_TIMEOUT: Duration = Duration::from_secs(120);

/// Memory state of a project as the host verified it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileProjectMemoryState {
    /// Normal memory.
    Ordinary,
    /// Own isolated memory.
    Isolated,
    /// The folder no longer matches the project. The owner must decide.
    Locked,
    Deleting,
    Deleted,
    /// Not verifiable right now. Never to be shown as normal memory.
    Unavailable,
    /// A state this app does not know.
    Unknown,
}

/// Switches of an isolated memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileProjectMemorySettings {
    pub read_general: bool,
    /// Older general entries of unknown origin. Only with `read_general`.
    pub include_unknown_origin: bool,
    pub read_projects: bool,
    /// Other projects may read this memory.
    pub released: bool,
}

/// What a project row says about its memory. It carries no IDs, because the
/// row derives `Debug`.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileProjectMemoryBadge {
    pub state: MobileProjectMemoryState,
    /// `None` = not known, never off.
    #[uniffi(default = None)]
    pub settings: Option<MobileProjectMemorySettings>,
}

/// One selected project, pinned to the release the owner saw.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileProjectSourceSelection {
    pub project_id: String,
    pub release_epoch: u64,
}

/// One released project that may be selected.
#[derive(uniffi::Record)]
pub struct MobileProjectMemorySource {
    pub project_id: String,
    pub label: String,
    pub release_epoch: u64,
}

/// Memory settings of one project. `None` means not known, never zero or off.
#[derive(uniffi::Record)]
pub struct MobileProjectMemory {
    pub project_key: String,
    pub label: String,
    pub project_id: Option<String>,
    pub part_id: Option<String>,
    /// Zero = the host has not registered the project yet.
    pub revision: u64,
    pub state: MobileProjectMemoryState,
    pub settings: Option<MobileProjectMemorySettings>,
    /// A pin the source list does not show at the same epoch is unavailable.
    pub selected: Vec<MobileProjectSourceSelection>,
    pub unknown_origin_entries: Option<u64>,
}

/// Owner answer for a locked folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileProjectFolderDecision {
    /// The folder is the project's new location.
    Moved,
    /// The nested folder belongs to the isolated project.
    PartOf,
    /// The folder is an ordinary project of its own.
    Separate,
}

/// Why the host did not create a project.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileProjectCreateRefusal {
    KnownProject,
    KnownRepository,
    KnownSubfolder,
    KnownParent,
    ScanLimit,
    ProjectLimit,
    RequestMismatch,
    Unavailable,
    Unknown,
}

/// A project to create. The three switches belong to an isolated memory only.
#[derive(uniffi::Record)]
pub struct MobileNewProject {
    /// New for every tap. The same ID never creates a second project.
    pub request_id: String,
    pub name: String,
    pub isolated: bool,
    #[uniffi(default = false)]
    pub read_general: bool,
    #[uniffi(default = false)]
    pub read_projects: bool,
    #[uniffi(default = false)]
    pub released: bool,
}

/// Changed settings of one project. `None` = unchanged.
#[derive(uniffi::Record)]
pub struct MobileProjectMemoryEdit {
    pub project_key: String,
    /// `None` only at revision zero.
    pub project_id: Option<String>,
    pub expected_revision: u64,
    #[uniffi(default = None)]
    pub read_general: Option<bool>,
    #[uniffi(default = None)]
    pub include_unknown_origin: Option<bool>,
    #[uniffi(default = None)]
    pub read_projects: Option<bool>,
    #[uniffi(default = None)]
    pub released: Option<bool>,
    /// Replaces the whole selection.
    #[uniffi(default = None)]
    pub sources: Option<Vec<MobileProjectSourceSelection>>,
}

/// One change the host wants confirmed. It can be used once, only on the
/// connection that asked, and never shows its token.
#[derive(uniffi::Object)]
pub struct MobileProjectConfirmation {
    pending: Mutex<Option<PendingChange>>,
}

struct PendingChange {
    link: Weak<Link>,
    request: PendingRequest,
}

/// The exact request with the host's token already in it.
enum PendingRequest {
    Create(wire::ProjectCreateParams),
    Memory(MemoryChange),
}

enum MemoryChange {
    Update(wire::ProjectMemoryUpdateParams),
    Relink(wire::ProjectMemoryRelinkParams),
    Delete(wire::ProjectMemoryDeleteParams),
}

#[derive(uniffi::Enum)]
pub enum MobileProjectCreateOutcome {
    /// `memory.project_key` is the real key. It is never derived from the name.
    Created {
        memory: MobileProjectMemory,
        session_id: Option<String>,
    },
    /// Nothing was created yet.
    ConfirmationRequired {
        confirmation: Arc<MobileProjectConfirmation>,
    },
    Refused {
        reason: MobileProjectCreateRefusal,
        existing_key: Option<String>,
        existing_label: Option<String>,
    },
    /// The project may exist. Read the list, never repeat automatically.
    Unknown,
}

#[derive(uniffi::Enum)]
pub enum MobileProjectMemoryOutcome {
    Applied {
        memory: MobileProjectMemory,
    },
    /// Nothing changed. `revision` is the current one.
    Conflict {
        revision: u64,
    },
    /// Nothing changed yet.
    ConfirmationRequired {
        confirmation: Arc<MobileProjectConfirmation>,
    },
    /// Nothing changed. The host does not say why.
    Unavailable,
    /// The change may have taken effect. Read again, never repeat automatically.
    Unknown,
}

impl From<wire::ProjectMemoryState> for MobileProjectMemoryState {
    fn from(state: wire::ProjectMemoryState) -> Self {
        match state {
            wire::ProjectMemoryState::Ordinary => Self::Ordinary,
            wire::ProjectMemoryState::Isolated => Self::Isolated,
            wire::ProjectMemoryState::Locked => Self::Locked,
            wire::ProjectMemoryState::Deleting => Self::Deleting,
            wire::ProjectMemoryState::Deleted => Self::Deleted,
            wire::ProjectMemoryState::Unavailable => Self::Unavailable,
            wire::ProjectMemoryState::Unknown => Self::Unknown,
        }
    }
}

impl From<wire::ProjectMemorySettings> for MobileProjectMemorySettings {
    fn from(settings: wire::ProjectMemorySettings) -> Self {
        Self {
            read_general: settings.read_general,
            include_unknown_origin: settings.include_unknown_origin,
            read_projects: settings.read_projects,
            released: settings.released,
        }
    }
}

impl From<wire::ProjectMemoryBadge> for MobileProjectMemoryBadge {
    fn from(badge: wire::ProjectMemoryBadge) -> Self {
        Self {
            state: badge.state.into(),
            settings: badge.settings.map(Into::into),
        }
    }
}

impl From<wire::ProjectMemorySource> for MobileProjectMemorySource {
    fn from(source: wire::ProjectMemorySource) -> Self {
        Self {
            project_id: source.project_id.as_str().to_owned(),
            label: source.label,
            release_epoch: source.release_epoch.get(),
        }
    }
}

impl From<wire::ProjectMemoryView> for MobileProjectMemory {
    fn from(view: wire::ProjectMemoryView) -> Self {
        Self {
            project_key: view.project_key,
            label: view.label,
            project_id: view.project_id.map(|id| id.as_str().to_owned()),
            part_id: view.part_id.map(|id| id.as_str().to_owned()),
            revision: view.revision,
            state: view.state.into(),
            settings: view.settings.map(Into::into),
            selected: view
                .selected
                .iter()
                .map(|source| MobileProjectSourceSelection {
                    project_id: source.project_id.as_str().to_owned(),
                    release_epoch: source.release_epoch.get(),
                })
                .collect(),
            unknown_origin_entries: view.unknown_origin_entries,
        }
    }
}

impl From<wire::ProjectCreateRefusal> for MobileProjectCreateRefusal {
    fn from(reason: wire::ProjectCreateRefusal) -> Self {
        match reason {
            wire::ProjectCreateRefusal::KnownProject => Self::KnownProject,
            wire::ProjectCreateRefusal::KnownRepository => Self::KnownRepository,
            wire::ProjectCreateRefusal::KnownSubfolder => Self::KnownSubfolder,
            wire::ProjectCreateRefusal::KnownParent => Self::KnownParent,
            wire::ProjectCreateRefusal::ScanLimit => Self::ScanLimit,
            wire::ProjectCreateRefusal::ProjectLimit => Self::ProjectLimit,
            wire::ProjectCreateRefusal::RequestMismatch => Self::RequestMismatch,
            wire::ProjectCreateRefusal::Unavailable => Self::Unavailable,
            wire::ProjectCreateRefusal::Unknown => Self::Unknown,
        }
    }
}

impl From<MobileProjectFolderDecision> for wire::ProjectFolderDecision {
    fn from(decision: MobileProjectFolderDecision) -> Self {
        match decision {
            MobileProjectFolderDecision::Moved => Self::Moved,
            MobileProjectFolderDecision::PartOf => Self::PartOf,
            MobileProjectFolderDecision::Separate => Self::Separate,
        }
    }
}

impl MobileProjectConfirmation {
    fn hold(link: &Arc<Link>, request: PendingRequest) -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(Some(PendingChange {
                link: Arc::downgrade(link),
                request,
            })),
        })
    }

    /// Spends the value, whatever follows.
    fn take(&self) -> Option<PendingChange> {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

impl PendingChange {
    /// The request, only for the connection the host issued its token on.
    fn on(self, active: &Arc<Link>) -> Option<PendingRequest> {
        self.link
            .upgrade()
            .is_some_and(|link| Arc::ptr_eq(&link, active))
            .then_some(self.request)
    }
}

fn expired() -> MobileError {
    session_error("The confirmation expired. Start again")
}

fn unconfirmed() -> MobileError {
    MobileError::Ambiguous {
        detail: "The change was not confirmed. Read again before trying again.".into(),
    }
}

/// The host's own assistant. A personal assistant is refused until PM-C.
fn target(project_key: String) -> wire::ProjectMemoryTarget {
    wire::ProjectMemoryTarget {
        project_key,
        instance_id: None,
    }
}

fn create_params(project: MobileNewProject) -> Result<wire::ProjectCreateParams, MobileError> {
    let params = wire::ProjectCreateParams {
        request_id: project.request_id,
        name: project.name,
        memory: if project.isolated {
            wire::ProjectMemoryChoice::Isolated
        } else {
            wire::ProjectMemoryChoice::Normal
        },
        read_general: project.read_general,
        read_projects: project.read_projects,
        released: project.released,
        instance_id: None,
        confirmation: None,
    };
    params.validate()?;
    Ok(params)
}

fn source_selection(
    source: &MobileProjectSourceSelection,
) -> Result<wire::ProjectSourceSelection, MobileError> {
    Ok(wire::ProjectSourceSelection {
        project_id: wire::ProjectId::parse(&source.project_id)?,
        release_epoch: NonZeroU64::new(source.release_epoch)
            .ok_or_else(|| session_error("Invalid project release"))?,
    })
}

fn update_params(
    edit: MobileProjectMemoryEdit,
) -> Result<wire::ProjectMemoryUpdateParams, MobileError> {
    let params = wire::ProjectMemoryUpdateParams {
        target: target(edit.project_key),
        project_id: edit
            .project_id
            .as_deref()
            .map(wire::ProjectId::parse)
            .transpose()?,
        expected_revision: edit.expected_revision,
        read_general: edit.read_general,
        include_unknown_origin: edit.include_unknown_origin,
        read_projects: edit.read_projects,
        released: edit.released,
        sources: edit
            .sources
            .map(|sources| {
                sources
                    .iter()
                    .map(source_selection)
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?,
        confirmation: None,
    };
    params.validate()?;
    Ok(params)
}

fn relink_params(
    project_key: String,
    project_id: &str,
    expected_revision: u64,
    decision: MobileProjectFolderDecision,
) -> Result<wire::ProjectMemoryRelinkParams, MobileError> {
    let params = wire::ProjectMemoryRelinkParams {
        project_key,
        project_id: wire::ProjectId::parse(project_id)?,
        expected_revision,
        decision: decision.into(),
        confirmation: None,
    };
    params.validate()?;
    Ok(params)
}

fn delete_params(
    project_key: String,
    project_id: &str,
    part_id: &str,
    expected_revision: u64,
    name: String,
) -> Result<wire::ProjectMemoryDeleteParams, MobileError> {
    let params = wire::ProjectMemoryDeleteParams {
        target: target(project_key),
        project_id: wire::ProjectId::parse(project_id)?,
        part_id: wire::PartId::parse(part_id)?,
        expected_revision,
        name,
        delete_chats: false,
        confirmation: None,
    };
    params.validate()?;
    Ok(params)
}

/// What a sent change came to. `closed`: the connection ended meanwhile, so a
/// revocation does not say whether the change took effect.
fn settle<T>(
    result: Result<T, MobileError>,
    closed: bool,
    unknown: T,
    check: impl FnOnce(&T) -> Result<(), PortError>,
) -> Result<T, MobileError> {
    match result {
        Ok(reply) => Ok(if check(&reply).is_ok() {
            reply
        } else {
            unknown
        }),
        Err(MobileError::Revoked) if closed => Ok(unknown),
        // The host answered: nothing changed.
        Err(
            error @ (MobileError::Revoked
            | MobileError::Denied { .. }
            | MobileError::Busy { .. }
            | MobileError::Session { .. }),
        ) => Err(error),
        Err(_) => Ok(unknown),
    }
}

/// Sends one change once. `sent` is set directly before the request starts.
async fn send_once<T>(
    link: &Link,
    sent: &AtomicBool,
    request: impl Future<Output = Result<T, PortError>>,
    unknown: T,
    check: impl FnOnce(&T) -> Result<(), PortError>,
) -> Result<T, MobileError> {
    if link.stop.is_cancelled() {
        return Err(MobileError::Disconnected);
    }
    sent.store(true, Ordering::Release);
    let result = link
        .request_with_policy(CHANGE_TIMEOUT, request, false, Some(unconfirmed()))
        .await;
    let closed = link.stop.is_cancelled() || link.backend.peer_revoked();
    settle(result, closed, unknown, check)
}

async fn send_create(
    link: &Arc<Link>,
    sent: &AtomicBool,
    params: wire::ProjectCreateParams,
) -> Result<MobileProjectCreateOutcome, MobileError> {
    let reply = send_once(
        link,
        sent,
        link.backend.port().project_create(params.clone()),
        wire::ProjectCreateResult::Unknown,
        |reply| reply.validate_for(&params),
    )
    .await?;
    Ok(match reply {
        wire::ProjectCreateResult::Created { memory, session_id } => {
            MobileProjectCreateOutcome::Created {
                memory: (*memory).into(),
                session_id: session_id.map(|id| id.as_str().to_owned()),
            }
        }
        wire::ProjectCreateResult::ConfirmationRequired { challenge } => {
            let request = PendingRequest::Create(wire::ProjectCreateParams {
                confirmation: Some(challenge.confirmation),
                ..params
            });
            MobileProjectCreateOutcome::ConfirmationRequired {
                confirmation: MobileProjectConfirmation::hold(link, request),
            }
        }
        wire::ProjectCreateResult::Refused { reason, existing } => {
            let (existing_key, existing_label) =
                existing.map(|name| (name.project_key, name.label)).unzip();
            MobileProjectCreateOutcome::Refused {
                reason: reason.into(),
                existing_key,
                existing_label,
            }
        }
        wire::ProjectCreateResult::Unknown => MobileProjectCreateOutcome::Unknown,
    })
}

async fn send_change(
    link: &Arc<Link>,
    sent: &AtomicBool,
    change: MemoryChange,
) -> Result<MobileProjectMemoryOutcome, MobileError> {
    let (request, target, expected) = match &change {
        MemoryChange::Update(params) => (
            link.backend.port().project_memory_update(params.clone()),
            params.target.clone(),
            Some(params.expected_revision),
        ),
        // A separate folder answers with the revision of another project.
        MemoryChange::Relink(params) => (
            link.backend.port().project_memory_relink(params.clone()),
            target(params.project_key.clone()),
            None,
        ),
        MemoryChange::Delete(params) => (
            link.backend.port().project_memory_delete(params.clone()),
            params.target.clone(),
            Some(params.expected_revision),
        ),
    };
    let reply = send_once(
        link,
        sent,
        request,
        wire::ProjectMemoryChange::Unknown,
        |reply| reply.validate_for(&target, expected),
    )
    .await?;
    Ok(match reply {
        wire::ProjectMemoryChange::Applied { memory } => MobileProjectMemoryOutcome::Applied {
            memory: (*memory).into(),
        },
        wire::ProjectMemoryChange::Conflict { revision } => {
            MobileProjectMemoryOutcome::Conflict { revision }
        }
        wire::ProjectMemoryChange::ConfirmationRequired { challenge } => {
            let request = PendingRequest::Memory(change.confirmed(challenge.confirmation));
            MobileProjectMemoryOutcome::ConfirmationRequired {
                confirmation: MobileProjectConfirmation::hold(link, request),
            }
        }
        wire::ProjectMemoryChange::Unavailable => MobileProjectMemoryOutcome::Unavailable,
        wire::ProjectMemoryChange::Unknown => MobileProjectMemoryOutcome::Unknown,
    })
}

impl MemoryChange {
    /// The same request with the host's token.
    fn confirmed(mut self, token: wire::ProjectConfirmation) -> Self {
        let confirmation = match &mut self {
            Self::Update(params) => &mut params.confirmation,
            Self::Relink(params) => &mut params.confirmation,
            Self::Delete(params) => &mut params.confirmation,
        };
        *confirmation = Some(token);
        self
    }
}

#[uniffi::export]
impl MobileCore {
    /// True when the connected host offers projects with their own memory.
    /// Sends no request.
    pub fn project_memory_supported(&self) -> bool {
        self.shared
            .state()
            .active()
            .is_ok_and(|link| wire::negotiated(link.backend.ack()))
    }

    pub fn project_memory_on_link(
        &self,
        project_key: String,
        expected_link: String,
    ) -> Result<MobileProjectMemory, MobileError> {
        let link = self.project_memory_link(&expected_link)?;
        let target = target(project_key);
        target.validate()?;
        self.run(async move {
            let view = link
                .domain_request(link.backend.port().project_memory(target.clone()))
                .await?;
            // The on-device port does not check its answer.
            view.validate_for(&target)?;
            Ok(view.into())
        })
    }

    /// The released projects this project may select.
    pub fn project_memory_sources_on_link(
        &self,
        project_key: String,
        expected_link: String,
    ) -> Result<Vec<MobileProjectMemorySource>, MobileError> {
        let link = self.project_memory_link(&expected_link)?;
        let target = target(project_key);
        target.validate()?;
        self.run(async move {
            let reply = link
                .domain_request(link.backend.port().project_memory_sources(target))
                .await?;
            reply.validate()?;
            Ok(reply.sources.into_iter().map(Into::into).collect())
        })
    }

    pub fn project_create_on_link(
        &self,
        project: MobileNewProject,
        expected_link: String,
    ) -> Result<MobileProjectCreateOutcome, MobileError> {
        let link = self.project_memory_link(&expected_link)?;
        self.create_project_once(link, create_params(project)?)
    }

    pub fn project_memory_update_on_link(
        &self,
        edit: MobileProjectMemoryEdit,
        expected_link: String,
    ) -> Result<MobileProjectMemoryOutcome, MobileError> {
        let link = self.project_memory_link(&expected_link)?;
        self.change_project_memory_once(link, MemoryChange::Update(update_params(edit)?))
    }

    /// Answers for a locked folder where it belongs.
    pub fn project_memory_relink_on_link(
        &self,
        project_key: String,
        project_id: String,
        expected_revision: u64,
        decision: MobileProjectFolderDecision,
        expected_link: String,
    ) -> Result<MobileProjectMemoryOutcome, MobileError> {
        let link = self.project_memory_link(&expected_link)?;
        let params = relink_params(project_key, &project_id, expected_revision, decision)?;
        self.change_project_memory_once(link, MemoryChange::Relink(params))
    }

    /// Deletes the project's own memory. Its chats stay.
    pub fn project_memory_delete_on_link(
        &self,
        project_key: String,
        project_id: String,
        part_id: String,
        expected_revision: u64,
        name: String,
        expected_link: String,
    ) -> Result<MobileProjectMemoryOutcome, MobileError> {
        let link = self.project_memory_link(&expected_link)?;
        let params = delete_params(project_key, &project_id, &part_id, expected_revision, name)?;
        self.change_project_memory_once(link, MemoryChange::Delete(params))
    }

    /// Only after the owner tapped on the shown effect.
    pub fn project_create_confirm(
        &self,
        confirmation: Arc<MobileProjectConfirmation>,
        expected_link: String,
    ) -> Result<MobileProjectCreateOutcome, MobileError> {
        let pending = confirmation.take().ok_or_else(expired)?;
        let link = self.project_memory_link(&expected_link)?;
        match pending.on(&link) {
            Some(PendingRequest::Create(params)) => self.create_project_once(link, params),
            Some(PendingRequest::Memory(_)) | None => Err(expired()),
        }
    }

    /// Only after the owner tapped on the shown effect.
    pub fn project_memory_confirm(
        &self,
        confirmation: Arc<MobileProjectConfirmation>,
        expected_link: String,
    ) -> Result<MobileProjectMemoryOutcome, MobileError> {
        let pending = confirmation.take().ok_or_else(expired)?;
        let link = self.project_memory_link(&expected_link)?;
        match pending.on(&link) {
            Some(PendingRequest::Memory(change)) => self.change_project_memory_once(link, change),
            Some(PendingRequest::Create(_)) | None => Err(expired()),
        }
    }
}

impl MobileCore {
    fn project_memory_link(&self, expected_link: &str) -> Result<Arc<Link>, MobileError> {
        let link = self.shared.state().active()?;
        link.require_visit(Some(expected_link))?;
        if !wire::negotiated(link.backend.ack()) {
            return Err(MobileError::Denied {
                detail: "Project memory is not supported".into(),
            });
        }
        Ok(link)
    }

    fn create_project_once(
        &self,
        link: Arc<Link>,
        params: wire::ProjectCreateParams,
    ) -> Result<MobileProjectCreateOutcome, MobileError> {
        let outcome = self.run_change(MobileProjectCreateOutcome::Unknown, |sent| async move {
            send_create(&link, &sent, params).await
        })?;
        if matches!(outcome, MobileProjectCreateOutcome::Created { .. }) {
            self.shared.notifier.sessions();
        }
        Ok(outcome)
    }

    fn change_project_memory_once(
        &self,
        link: Arc<Link>,
        change: MemoryChange,
    ) -> Result<MobileProjectMemoryOutcome, MobileError> {
        let outcome = self.run_change(MobileProjectMemoryOutcome::Unknown, |sent| async move {
            send_change(&link, &sent, change).await
        })?;
        if matches!(outcome, MobileProjectMemoryOutcome::Applied { .. }) {
            self.shared.notifier.sessions();
        }
        Ok(outcome)
    }

    /// Runs one change. When the runtime ends after the request started, the
    /// outcome is open.
    fn run_change<T, F>(
        &self,
        unknown: T,
        change: impl FnOnce(Arc<AtomicBool>) -> F,
    ) -> Result<T, MobileError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, MobileError>> + Send + 'static,
    {
        let sent = Arc::new(AtomicBool::new(false));
        let operation = change(Arc::clone(&sent));
        match self.run(async move { Ok(operation.await) }) {
            Ok(result) => result,
            Err(_) if sent.load(Ordering::Acquire) => Ok(unknown),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests;
