//! Projects with their own memory: create them, read their settings and change
//! them. Each call is one request on the already connected session port; the
//! host decides on every call. There is no retry and no local fallback.
//!
//! This needs [`crate::RemoteBuilder::with_project_memory`] and the host's
//! grant. A change that widens access, connects a folder or deletes memory is
//! answered with a pending value first. It takes effect only when the owner has
//! decided and the application passes that value back.

use harw_protocol::project_memory as wire;
use harw_protocol::session_wire::HelloAck;
use harw_protocol::{PortError, SessionPort};

use super::views::ProjectMemoryStateV1;
use super::{RemoteBuilder, RemoteHarwness, session_error};
use crate::remote_error::call_error;
use crate::{
    AssistantInstanceId, RemoteCallErrorKind, RemoteSessionRef, RemoteSource, Result, SdkError,
};

/// The local opt-in together with the host's grant on this connection.
#[derive(Clone, Copy, Default)]
pub(super) struct ProjectMemoryGrant(bool);

impl ProjectMemoryGrant {
    pub(super) fn negotiated(requested: bool, ack: &HelloAck) -> Self {
        Self(requested && wire::negotiated(ack))
    }
}

impl RemoteBuilder {
    /// Opt in to projects with their own memory on this connection. Such
    /// projects and their chats become visible to this client; without the
    /// opt-in the host leaves them out. This only offers an existing feature;
    /// the host decides on every call. It enables neither the views of
    /// [`Self::with_session_views`] nor [`Self::with_session_management`].
    #[must_use]
    pub fn with_project_memory(mut self) -> Self {
        self.project_memory = true;
        self
    }
}

/// Memory settings of one project as the host verified them, bound to the
/// client that read them. Changes compare the revision of this value.
#[derive(Clone)]
pub struct ProjectMemoryV1 {
    origin: RemoteSource,
    view: Box<wire::ProjectMemoryView>,
}

impl ProjectMemoryV1 {
    /// Opaque project key, never a path.
    #[must_use]
    pub fn workspace_key(&self) -> &str {
        &self.view.project_key
    }

    /// Untrusted display label, never a path for local operations.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.view.label
    }

    /// The hosted assistant whose memory this is. None: the host's local
    /// assistant.
    #[must_use]
    pub fn assistant(&self) -> Option<&AssistantInstanceId> {
        self.view.instance_id.as_ref()
    }

    /// Memory state of the project.
    #[must_use]
    pub fn state(&self) -> ProjectMemoryStateV1 {
        ProjectMemoryStateV1::from_wire(self.view.state)
    }

    /// Revision of these settings. Zero: the project is not registered yet.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.view.revision
    }

    /// Switches of a separate memory. None: there is none, or the host could
    /// not verify it; never read it as off.
    #[must_use]
    pub fn settings(&self) -> Option<ProjectMemorySettingsV1> {
        self.view.settings.map(|settings| ProjectMemorySettingsV1 {
            read_general: settings.read_general,
            include_unknown_origin: settings.include_unknown_origin,
            read_projects: settings.read_projects,
            released: settings.released,
        })
    }

    /// The selected sources. A pin that is missing in the answer of
    /// [`RemoteHarwness::project_memory_sources_v1`] is unavailable.
    #[must_use]
    pub fn selected(&self) -> Vec<ProjectSourcePinV1> {
        self.view
            .selected
            .iter()
            .map(|selection| ProjectSourcePinV1 {
                origin: self.origin.clone(),
                selection: selection.clone(),
            })
            .collect()
    }

    /// Number of older general entries of unknown origin. None: not counted,
    /// which is not zero.
    #[must_use]
    pub fn unknown_origin_entries(&self) -> Option<u64> {
        self.view.unknown_origin_entries
    }

    fn target(&self) -> wire::ProjectMemoryTarget {
        wire::ProjectMemoryTarget {
            project_key: self.view.project_key.clone(),
            instance_id: self.view.instance_id.clone(),
        }
    }
}

/// Switches of a separate project memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProjectMemorySettingsV1 {
    /// May read general memory.
    pub read_general: bool,
    /// May also read older general entries of unknown origin.
    pub include_unknown_origin: bool,
    /// May read knowledge of other projects.
    pub read_projects: bool,
    /// Other projects may read this memory.
    pub released: bool,
}

/// Opaque selection of one released project, pinned to the release the owner
/// saw. Releasing that project again needs a new selection.
#[derive(Clone, PartialEq, Eq)]
pub struct ProjectSourcePinV1 {
    origin: RemoteSource,
    selection: wire::ProjectSourceSelection,
}

/// One released project that may be selected as a source.
#[derive(Clone)]
#[non_exhaustive]
pub struct ProjectMemorySourceV1 {
    /// Untrusted display label.
    pub label: String,
    /// Selects this source in [`ProjectMemoryUpdateV1::sources`].
    pub pin: ProjectSourcePinV1,
}

/// Switches of the separate memory of a new project. All are off by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IsolatedMemoryV1 {
    /// May read general memory.
    pub read_general: bool,
    /// May read knowledge of other projects.
    pub read_projects: bool,
    /// Other projects may read this memory.
    pub released: bool,
}

/// A project to create.
#[derive(Clone)]
pub struct NewProjectV1 {
    params: wire::ProjectCreateParams,
}

impl NewProjectV1 {
    /// A project with normal memory.
    ///
    /// The caller chooses `request_id` (1 to 128 printable ASCII characters
    /// without spaces) and keeps it: the same ID with the same content creates
    /// nothing new. After [`ProjectCreationV1::Unknown`] read the projects
    /// again, and repeat the request only when the owner decides so.
    #[must_use]
    pub fn new(request_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            params: wire::ProjectCreateParams {
                request_id: request_id.into(),
                name: name.into(),
                memory: wire::ProjectMemoryChoice::Normal,
                read_general: false,
                read_projects: false,
                released: false,
                instance_id: None,
                confirmation: None,
            },
        }
    }

    /// Give the project its own memory. An existing project cannot be
    /// converted later.
    #[must_use]
    pub fn with_isolated_memory(mut self, memory: IsolatedMemoryV1) -> Self {
        self.params.memory = wire::ProjectMemoryChoice::Isolated;
        self.params.read_general = memory.read_general;
        self.params.read_projects = memory.read_projects;
        self.params.released = memory.released;
        self
    }

    /// Create the project for a hosted assistant instead of the host's local
    /// assistant.
    #[must_use]
    pub fn for_assistant(mut self, assistant: AssistantInstanceId) -> Self {
        self.params.instance_id = Some(assistant);
        self
    }
}

/// A change of memory settings. None leaves a value unchanged.
#[derive(Clone, Default)]
pub struct ProjectMemoryUpdateV1 {
    /// May read general memory.
    pub read_general: Option<bool>,
    /// May also read older general entries of unknown origin. They may contain
    /// knowledge from other projects.
    pub include_unknown_origin: Option<bool>,
    /// May read knowledge of other projects.
    pub read_projects: Option<bool>,
    /// Other projects may read this memory.
    pub released: Option<bool>,
    /// Replaces the whole selection of sources; an empty list clears it.
    pub sources: Option<Vec<ProjectSourcePinV1>>,
}

/// The owner's answer for a folder that no longer matches its project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectFolderDecisionV1 {
    /// The folder is the project's new location.
    Moved,
    /// The nested folder belongs to the project with separate memory.
    PartOf,
    /// The folder is an ordinary project of its own.
    Separate,
}

impl ProjectFolderDecisionV1 {
    fn to_wire(self) -> wire::ProjectFolderDecision {
        match self {
            Self::Moved => wire::ProjectFolderDecision::Moved,
            Self::PartOf => wire::ProjectFolderDecision::PartOf,
            Self::Separate => wire::ProjectFolderDecision::Separate,
        }
    }
}

/// Key and display name of an existing project.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProjectNameV1 {
    /// Opaque project key, never a path.
    pub workspace_key: String,
    /// Untrusted display label.
    pub label: String,
}

/// Why the host did not create a project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProjectCreateRefusalV1 {
    /// The host already knows this folder.
    KnownProject,
    /// The host already knows the repository through another folder.
    KnownRepository,
    /// The host already knows a folder below this one.
    KnownSubfolder,
    /// The folder lies inside a known project.
    KnownParent,
    /// The search below the folder reached its limit.
    ScanLimit,
    /// The host reached its limit of projects.
    ProjectLimit,
    /// The request ID was already used with other content.
    RequestMismatch,
    /// The host cannot check or create projects right now.
    Unavailable,
    /// A reason outside this SDK's vocabulary.
    Unknown,
}

impl ProjectCreateRefusalV1 {
    fn from_wire(reason: wire::ProjectCreateRefusal) -> Self {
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

/// Outcome of [`RemoteHarwness::create_project_v1`].
#[must_use]
#[non_exhaustive]
pub enum ProjectCreationV1 {
    /// The project exists.
    Created {
        /// Settings with the real project key; never derive one from the name.
        memory: ProjectMemoryV1,
        /// First chat of the project if the host created one.
        session: Option<RemoteSessionRef>,
    },
    /// Nothing was created. The owner must decide first.
    ConfirmationRequired(PendingProjectCreationV1),
    /// Nothing was created.
    Refused {
        /// Why the host refused.
        reason: ProjectCreateRefusalV1,
        /// The project that stands in the way, if the host names it.
        existing: Option<ProjectNameV1>,
    },
    /// The project may have been created. Read again, never repeat
    /// automatically.
    Unknown,
}

/// Outcome of a change to an existing project memory.
#[must_use]
#[non_exhaustive]
pub enum ProjectMemoryChangeV1 {
    /// The change took effect. Contains the new settings.
    Applied(ProjectMemoryV1),
    /// Nothing changed, because the settings changed in the meantime.
    Conflict {
        /// The current revision. Read the settings again.
        revision: u64,
    },
    /// Nothing changed. The owner must decide first.
    ConfirmationRequired(PendingProjectMemoryChangeV1),
    /// Nothing changed: a source or the request is not available.
    Unavailable,
    /// The change may have taken effect. Read again, never repeat
    /// automatically.
    Unknown,
}

/// A creation that waits for the owner's decision. Dropping it declines.
#[must_use = "nothing is created until the owner confirms"]
pub struct PendingProjectCreationV1 {
    origin: RemoteSource,
    /// Without a token; only the confirmation adds it.
    params: Box<wire::ProjectCreateParams>,
    challenge: wire::ProjectMemoryChallenge,
}

impl PendingProjectCreationV1 {
    /// When the host stops accepting this confirmation, in RFC 3339.
    #[must_use]
    pub fn expires_at(&self) -> String {
        self.challenge.expires_at.to_string()
    }
}

/// A memory change that waits for the owner's decision. Dropping it declines.
#[must_use = "nothing changes until the owner confirms"]
pub struct PendingProjectMemoryChangeV1 {
    origin: RemoteSource,
    change: Box<Change>,
    challenge: wire::ProjectMemoryChallenge,
}

impl PendingProjectMemoryChangeV1 {
    /// When the host stops accepting this confirmation, in RFC 3339.
    #[must_use]
    pub fn expires_at(&self) -> String {
        self.challenge.expires_at.to_string()
    }
}

/// One change request without a token.
enum Change {
    Update(wire::ProjectMemoryUpdateParams),
    Relink(wire::ProjectMemoryRelinkParams),
    Delete(wire::ProjectMemoryDeleteParams),
}

impl Change {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Update(params) => params
                .validate()
                .map_err(|_| invalid("the change is empty or does not fit this project")),
            Self::Relink(params) => params
                .validate()
                .map_err(|_| invalid("the project cannot be linked to a folder")),
            Self::Delete(params) => params
                .validate()
                .map_err(|_| invalid("the project name must be typed exactly")),
        }
    }

    /// Sends the request once. The host binds a token to the otherwise
    /// unchanged request.
    async fn send(
        &self,
        port: &dyn SessionPort,
        confirmation: Option<wire::ProjectConfirmation>,
    ) -> Result<wire::ProjectMemoryChange, PortError> {
        match self {
            Self::Update(params) => {
                port.project_memory_update(wire::ProjectMemoryUpdateParams {
                    confirmation,
                    ..params.clone()
                })
                .await
            }
            Self::Relink(params) => {
                port.project_memory_relink(wire::ProjectMemoryRelinkParams {
                    confirmation,
                    ..params.clone()
                })
                .await
            }
            Self::Delete(params) => {
                port.project_memory_delete(wire::ProjectMemoryDeleteParams {
                    confirmation,
                    ..params.clone()
                })
                .await
            }
        }
    }
}

/// A fixed text: the refused value can be private.
fn invalid(reason: &'static str) -> SdkError {
    SdkError::invalid("project_memory", reason)
}

impl RemoteHarwness {
    fn require_same_client(&self, origin: &RemoteSource) -> Result<()> {
        if self.source() != origin {
            return Err(SdkError::ForeignSessionSource);
        }
        Ok(())
    }

    fn require_project_memory(&self) -> Result<()> {
        if !self.project_memory.0 {
            return Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied));
        }
        Ok(())
    }

    fn memory(&self, view: Box<wire::ProjectMemoryView>) -> ProjectMemoryV1 {
        ProjectMemoryV1 {
            origin: self.origin.clone(),
            view,
        }
    }

    /// Read the memory settings of one project. `workspace_key` is the key the
    /// host lists; without `assistant` the host's local assistant is meant.
    ///
    /// # Errors
    /// Authority denied without [`crate::RemoteBuilder::with_project_memory`]
    /// and the host's grant, and [`SdkError::InvalidInput`] for an invalid key;
    /// both without a request. Host and connection failures are
    /// [`SdkError::Session`] on a local socket and [`SdkError::RemoteCall`] on a
    /// node connection.
    pub async fn project_memory_v1(
        &self,
        workspace_key: &str,
        assistant: Option<&AssistantInstanceId>,
    ) -> Result<ProjectMemoryV1> {
        self.require_project_memory()?;
        let target = wire::ProjectMemoryTarget {
            project_key: workspace_key.to_owned(),
            instance_id: assistant.cloned(),
        };
        target
            .validate()
            .map_err(|_| invalid("the project key is invalid"))?;
        let view = self
            .port()
            .project_memory(target)
            .await
            .map_err(|error| call_error(&self.origin, error, session_error))?;
        Ok(self.memory(Box::new(view)))
    }

    /// List the released projects that `memory` may select as sources.
    ///
    /// # Errors
    /// [`SdkError::ForeignSessionSource`] for another client's value and
    /// authority denied without [`crate::RemoteBuilder::with_project_memory`]
    /// and the host's grant; both without a request. Host and connection
    /// failures are [`SdkError::Session`] on a local socket and
    /// [`SdkError::RemoteCall`] on a node connection.
    pub async fn project_memory_sources_v1(
        &self,
        memory: &ProjectMemoryV1,
    ) -> Result<Vec<ProjectMemorySourceV1>> {
        self.require_same_client(&memory.origin)?;
        self.require_project_memory()?;
        let target = memory.target();
        target
            .validate()
            .map_err(|_| invalid("the project key is invalid"))?;
        let reply = self
            .port()
            .project_memory_sources(target)
            .await
            .map_err(|error| call_error(&self.origin, error, session_error))?;
        Ok(reply
            .sources
            .into_iter()
            .map(|source| ProjectMemorySourceV1 {
                label: source.label,
                pin: ProjectSourcePinV1 {
                    origin: self.origin.clone(),
                    selection: wire::ProjectSourceSelection {
                        project_id: source.project_id,
                        release_epoch: source.release_epoch,
                    },
                },
            })
            .collect())
    }

    /// Create a project. Sends one request and never repeats it.
    ///
    /// # Errors
    /// Authority denied without [`crate::RemoteBuilder::with_project_memory`]
    /// and the host's grant, and [`SdkError::InvalidInput`] for an invalid
    /// request ID or name; both without a request. Host and connection failures
    /// are [`SdkError::Session`] on a local socket and [`SdkError::RemoteCall`]
    /// on a node connection. An error means that nothing was sent or that the
    /// host refused. [`ProjectCreationV1::Unknown`] means that the project may
    /// exist: read again.
    pub async fn create_project_v1(&self, project: &NewProjectV1) -> Result<ProjectCreationV1> {
        self.require_project_memory()?;
        project
            .params
            .validate()
            .map_err(|_| invalid("the request ID or the project name is invalid"))?;
        self.send_creation(Box::new(project.params.clone()), None)
            .await
    }

    /// Change the memory settings of a project. Turning access on or adding a
    /// source needs the owner's confirmation. Sends one request and never
    /// repeats it.
    ///
    /// # Errors
    /// [`SdkError::ForeignSessionSource`] for another client's settings or
    /// source, authority denied without
    /// [`crate::RemoteBuilder::with_project_memory`] and the host's grant, and
    /// [`SdkError::InvalidInput`] for an empty or contradictory change; all
    /// without a request. Host and connection failures are
    /// [`SdkError::Session`] on a local socket and [`SdkError::RemoteCall`] on a
    /// node connection. An error means that nothing was sent or that the host
    /// refused. [`ProjectMemoryChangeV1::Unknown`] means that the change may
    /// have taken effect: read again.
    pub async fn update_project_memory_v1(
        &self,
        memory: &ProjectMemoryV1,
        change: &ProjectMemoryUpdateV1,
    ) -> Result<ProjectMemoryChangeV1> {
        self.require_same_client(&memory.origin)?;
        for pin in change.sources.iter().flatten() {
            self.require_same_client(&pin.origin)?;
        }
        self.require_project_memory()?;
        let change = Change::Update(wire::ProjectMemoryUpdateParams {
            target: memory.target(),
            project_id: memory.view.project_id.clone(),
            expected_revision: memory.view.revision,
            read_general: change.read_general,
            include_unknown_origin: change.include_unknown_origin,
            read_projects: change.read_projects,
            released: change.released,
            sources: change
                .sources
                .as_ref()
                .map(|pins| pins.iter().map(|pin| pin.selection.clone()).collect()),
            confirmation: None,
        });
        change.validate()?;
        self.send_change(Box::new(change), None).await
    }

    /// Answer for a locked folder. `memory` must be the settings read with the
    /// key of that folder. The owner's confirmation is needed. Sends one
    /// request and never repeats it.
    ///
    /// # Errors
    /// [`SdkError::ForeignSessionSource`] for another client's settings,
    /// authority denied without [`crate::RemoteBuilder::with_project_memory`]
    /// and the host's grant, and [`SdkError::InvalidInput`] when the host named
    /// no registered project for the folder; all without a request. Host and
    /// connection failures are [`SdkError::Session`] on a local socket and
    /// [`SdkError::RemoteCall`] on a node connection. An error means that
    /// nothing was sent or that the host refused.
    /// [`ProjectMemoryChangeV1::Unknown`] means that the change may have taken
    /// effect: read again.
    pub async fn relink_project_memory_v1(
        &self,
        memory: &ProjectMemoryV1,
        decision: ProjectFolderDecisionV1,
    ) -> Result<ProjectMemoryChangeV1> {
        self.require_same_client(&memory.origin)?;
        self.require_project_memory()?;
        let project_id = memory
            .view
            .project_id
            .clone()
            .ok_or_else(|| invalid("the project is not registered"))?;
        let change = Change::Relink(wire::ProjectMemoryRelinkParams {
            project_key: memory.view.project_key.clone(),
            project_id,
            expected_revision: memory.view.revision,
            decision: decision.to_wire(),
            confirmation: None,
        });
        change.validate()?;
        self.send_change(Box::new(change), None).await
    }

    /// Delete the separate memory of a project. `typed_name` is what the owner
    /// typed: never fill in the label, the host compares it exactly with the
    /// project name. Chats stay unless `delete_chats` is set. The owner's
    /// confirmation is needed. Sends one request and never repeats it.
    ///
    /// # Errors
    /// [`SdkError::ForeignSessionSource`] for another client's settings,
    /// authority denied without [`crate::RemoteBuilder::with_project_memory`]
    /// and the host's grant, and [`SdkError::InvalidInput`] for an empty name or
    /// a project without a separate memory; all without a request. Host and
    /// connection failures are [`SdkError::Session`] on a local socket and
    /// [`SdkError::RemoteCall`] on a node connection. An error means that
    /// nothing was sent or that the host refused.
    /// [`ProjectMemoryChangeV1::Unknown`] means that the memory may be deleted:
    /// read again.
    pub async fn delete_project_memory_v1(
        &self,
        memory: &ProjectMemoryV1,
        typed_name: &str,
        delete_chats: bool,
    ) -> Result<ProjectMemoryChangeV1> {
        self.require_same_client(&memory.origin)?;
        self.require_project_memory()?;
        let (Some(project_id), Some(part_id)) =
            (memory.view.project_id.clone(), memory.view.part_id.clone())
        else {
            return Err(invalid("the project has no separate memory"));
        };
        let change = Change::Delete(wire::ProjectMemoryDeleteParams {
            target: memory.target(),
            project_id,
            part_id,
            expected_revision: memory.view.revision,
            name: typed_name.to_owned(),
            delete_chats,
            confirmation: None,
        });
        change.validate()?;
        self.send_change(Box::new(change), None).await
    }

    /// Confirm a pending creation. Call this only after the owner has seen the
    /// effect and decided, never from an agent, a tool or a timer. Sends the
    /// unchanged request once with the host's token. The host may ask again,
    /// for example after the confirmation expired or the connection was
    /// renewed; that needs a new decision of the owner.
    ///
    /// # Errors
    /// [`SdkError::ForeignSessionSource`] for another client's value and
    /// authority denied without the host's grant; both without a request. Host
    /// and connection failures are [`SdkError::Session`] on a local socket and
    /// [`SdkError::RemoteCall`] on a node connection. An error means that
    /// nothing was sent or that the host refused.
    /// [`ProjectCreationV1::Unknown`] means that the project may exist: read
    /// again.
    pub async fn confirm_project_creation_v1(
        &self,
        pending: PendingProjectCreationV1,
    ) -> Result<ProjectCreationV1> {
        self.require_same_client(&pending.origin)?;
        self.require_project_memory()?;
        self.send_creation(pending.params, Some(pending.challenge.confirmation))
            .await
    }

    /// Confirm a pending change. Call this only after the owner has seen the
    /// effect and decided, never from an agent, a tool or a timer. Sends the
    /// unchanged request once with the host's token. The host may ask again,
    /// for example after the confirmation expired or the connection was
    /// renewed; that needs a new decision of the owner.
    ///
    /// # Errors
    /// [`SdkError::ForeignSessionSource`] for another client's value and
    /// authority denied without the host's grant; both without a request. Host
    /// and connection failures are [`SdkError::Session`] on a local socket and
    /// [`SdkError::RemoteCall`] on a node connection. An error means that
    /// nothing was sent or that the host refused.
    /// [`ProjectMemoryChangeV1::Unknown`] means that the change may have taken
    /// effect: read again.
    pub async fn confirm_project_memory_change_v1(
        &self,
        pending: PendingProjectMemoryChangeV1,
    ) -> Result<ProjectMemoryChangeV1> {
        self.require_same_client(&pending.origin)?;
        self.require_project_memory()?;
        self.send_change(pending.change, Some(pending.challenge.confirmation))
            .await
    }

    async fn send_creation(
        &self,
        params: Box<wire::ProjectCreateParams>,
        confirmation: Option<wire::ProjectConfirmation>,
    ) -> Result<ProjectCreationV1> {
        let reply = self
            .port()
            .project_create(wire::ProjectCreateParams {
                confirmation,
                ..(*params).clone()
            })
            .await
            .map_err(|error| call_error(&self.origin, error, session_error))?;
        Ok(match reply {
            wire::ProjectCreateResult::Created { memory, session_id } => {
                ProjectCreationV1::Created {
                    memory: self.memory(memory),
                    session: session_id.map(|id| self.session_ref(&id)),
                }
            }
            wire::ProjectCreateResult::ConfirmationRequired { challenge } => {
                ProjectCreationV1::ConfirmationRequired(PendingProjectCreationV1 {
                    origin: self.origin.clone(),
                    params,
                    challenge,
                })
            }
            wire::ProjectCreateResult::Refused { reason, existing } => ProjectCreationV1::Refused {
                reason: ProjectCreateRefusalV1::from_wire(reason),
                existing: existing.map(|name| ProjectNameV1 {
                    workspace_key: name.project_key,
                    label: name.label,
                }),
            },
            wire::ProjectCreateResult::Unknown => ProjectCreationV1::Unknown,
        })
    }

    async fn send_change(
        &self,
        change: Box<Change>,
        confirmation: Option<wire::ProjectConfirmation>,
    ) -> Result<ProjectMemoryChangeV1> {
        let port = self.port();
        let reply = change
            .send(port.as_ref(), confirmation)
            .await
            .map_err(|error| call_error(&self.origin, error, session_error))?;
        Ok(match reply {
            wire::ProjectMemoryChange::Applied { memory } => {
                ProjectMemoryChangeV1::Applied(self.memory(memory))
            }
            wire::ProjectMemoryChange::Conflict { revision } => {
                ProjectMemoryChangeV1::Conflict { revision }
            }
            wire::ProjectMemoryChange::ConfirmationRequired { challenge } => {
                ProjectMemoryChangeV1::ConfirmationRequired(PendingProjectMemoryChangeV1 {
                    origin: self.origin.clone(),
                    change,
                    challenge,
                })
            }
            wire::ProjectMemoryChange::Unavailable => ProjectMemoryChangeV1::Unavailable,
            wire::ProjectMemoryChange::Unknown => ProjectMemoryChangeV1::Unknown,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::future::ready;
    use std::sync::{Arc, Mutex};

    use harw_protocol::session_wire::{
        ApprovalRespondParams, AttachAck, AttachParams, ClientCaps, CreateParams, FrameEnvelope,
        HelloParams, HistoryParams, InterruptParams, RespondResult, SESSION_WIRE_MINOR,
        SessionSummary, SetEffortParams, SetModeParams, SetModelParams, SubmitParams, SubmitResult,
        features,
    };
    use harw_protocol::{FrameSource, PortFuture};
    use serde_json::{Value, json};

    use super::*;
    use crate::approval::default_handler;
    use crate::remote::{attachments, control, renewal, views};

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;
    type Requests = Arc<Mutex<Vec<(&'static str, Value)>>>;

    /// Records every request and answers with the next prepared value.
    struct FakePort {
        requests: Requests,
        answers: Mutex<VecDeque<Value>>,
    }

    impl FakePort {
        fn answer(
            &self,
            method: &'static str,
            params: serde_json::Result<Value>,
        ) -> Result<Value, PortError> {
            let params = params.map_err(|_| PortError::NotFound)?;
            if let Ok(mut requests) = self.requests.lock() {
                requests.push((method, params));
            }
            self.answers
                .lock()
                .ok()
                .and_then(|mut answers| answers.pop_front())
                .ok_or(PortError::NotFound)
        }
    }

    macro_rules! never_dispatched {
        ($(fn $method:ident($input:ty) -> $output:ty;)*) => {
            $(fn $method(&self, _: $input) -> PortFuture<'_, $output> {
                Box::pin(ready(Err(PortError::NotFound)))
            })*
        };
    }

    macro_rules! recorded {
        ($(fn $method:ident($input:ty) -> $output:ty;)*) => {
            $(fn $method(&self, params: $input) -> PortFuture<'_, $output> {
                let answer = self.answer(stringify!($method), serde_json::to_value(&params));
                Box::pin(ready(answer.and_then(|value| {
                    serde_json::from_value(value).map_err(|_| PortError::NotFound)
                })))
            })*
        };
    }

    impl SessionPort for FakePort {
        fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
            Box::pin(ready(Err(PortError::NotFound)))
        }

        never_dispatched! {
            fn hello(HelloParams) -> HelloAck;
            fn create(CreateParams) -> SessionSummary;
            fn attach(AttachParams) -> (AttachAck, Box<dyn FrameSource>);
            fn detach(harw_types::SessionId) -> ();
            fn history(HistoryParams) -> Vec<FrameEnvelope>;
            fn submit(SubmitParams) -> SubmitResult;
            fn interrupt(InterruptParams) -> ();
            fn resume(harw_types::SessionId) -> ();
            fn close(harw_types::SessionId) -> ();
            fn respond(ApprovalRespondParams) -> RespondResult;
            fn set_model(SetModelParams) -> ();
            fn set_mode(SetModeParams) -> ();
            fn set_effort(SetEffortParams) -> ();
        }

        recorded! {
            fn project_create(wire::ProjectCreateParams) -> wire::ProjectCreateResult;
            fn project_memory(wire::ProjectMemoryTarget) -> wire::ProjectMemoryView;
            fn project_memory_update(wire::ProjectMemoryUpdateParams) -> wire::ProjectMemoryChange;
            fn project_memory_sources(wire::ProjectMemoryTarget) -> wire::ProjectMemorySourcesResult;
            fn project_memory_relink(wire::ProjectMemoryRelinkParams) -> wire::ProjectMemoryChange;
            fn project_memory_delete(wire::ProjectMemoryDeleteParams) -> wire::ProjectMemoryChange;
        }
    }

    fn ack() -> HelloAck {
        HelloAck {
            wire_minor: SESSION_WIRE_MINOR,
            features: vec![features::PROJECT_MEMORY_V1.into()],
            host_epoch: 1,
            granted: ClientCaps::OPERATE,
        }
    }

    fn client(
        granted: bool,
        answers: impl IntoIterator<Item = Value>,
    ) -> (RemoteHarwness, Requests) {
        let requests = Requests::default();
        let port: Arc<dyn SessionPort> = Arc::new(FakePort {
            requests: Arc::clone(&requests),
            answers: Mutex::new(answers.into_iter().collect()),
        });
        let hello = ack();
        let client = RemoteHarwness {
            views: views::ViewGrants::negotiated(false, &hello),
            manage: control::ManageGrants::negotiated(false, &hello),
            project_memory: ProjectMemoryGrant::negotiated(granted, &hello),
            attachment_rights: attachments::AttachmentRights::default(),
            link: renewal::fixed(port),
            origin: RemoteSource::local(),
            approvals: default_handler(),
            label: "test".to_owned(),
            compact: false,
            turn_timeout: None,
        };
        (client, requests)
    }

    fn sent(requests: &Requests) -> Result<Vec<(&'static str, Value)>, &'static str> {
        Ok(requests.lock().map_err(|_| "requests poisoned")?.clone())
    }

    fn isolated(revision: u64) -> Value {
        json!({
            "project_key": "notes", "label": "Notes", "project_id": "a1".repeat(16),
            "part_id": "b2".repeat(32), "revision": revision, "state": "isolated",
            "settings": {"read_general": true, "include_unknown_origin": false,
                         "read_projects": false, "released": false}
        })
    }

    /// Settings at revision 3 as `origin` read them.
    fn memory(origin: &RemoteSource) -> serde_json::Result<ProjectMemoryV1> {
        Ok(ProjectMemoryV1 {
            origin: origin.clone(),
            view: Box::new(serde_json::from_value(isolated(3))?),
        })
    }

    fn pin(origin: &RemoteSource) -> serde_json::Result<ProjectSourcePinV1> {
        Ok(ProjectSourcePinV1 {
            origin: origin.clone(),
            selection: serde_json::from_value(
                json!({"project_id": "d4".repeat(16), "release_epoch": 2}),
            )?,
        })
    }

    fn question(pair: &str) -> Value {
        json!({
            "result": "confirmation_required",
            "challenge": {"confirmation": pair.repeat(32), "expires_at": "2026-12-22T00:00:00Z"}
        })
    }

    fn general_on() -> ProjectMemoryUpdateV1 {
        ProjectMemoryUpdateV1 {
            read_general: Some(true),
            ..ProjectMemoryUpdateV1::default()
        }
    }

    /// `request` with the token made of `pair`.
    fn confirmed(request: &Value, pair: &str) -> Value {
        let mut request = request.clone();
        request["confirmation"] = json!(pair.repeat(32));
        request
    }

    #[test]
    fn the_grant_needs_opt_in_feature_caps_and_version() {
        let granted = |requested, ack: &HelloAck| ProjectMemoryGrant::negotiated(requested, ack).0;
        let good = ack();
        assert!(granted(true, &good));
        assert!(!granted(false, &good));
        assert!(!ProjectMemoryGrant::default().0);
        let mut bad = good.clone();
        bad.features.clear();
        assert!(!granted(true, &bad));
        bad = good.clone();
        bad.granted.steer = false;
        assert!(!granted(true, &bad));
        bad = good.clone();
        bad.granted.observe = false;
        assert!(!granted(true, &bad));
        bad = good;
        bad.wire_minor = wire::PROJECT_MEMORY_WIRE_MINOR - 1;
        assert!(!granted(true, &bad));
    }

    #[test]
    fn every_verified_state_keeps_its_meaning() {
        use wire::ProjectMemoryState as Wire;
        for (state, expected) in [
            (Wire::Ordinary, ProjectMemoryStateV1::Ordinary),
            (Wire::Isolated, ProjectMemoryStateV1::Isolated),
            (Wire::Locked, ProjectMemoryStateV1::Locked),
            (Wire::Deleting, ProjectMemoryStateV1::Deleting),
            (Wire::Deleted, ProjectMemoryStateV1::Deleted),
            (Wire::Unavailable, ProjectMemoryStateV1::Unavailable),
            (Wire::Unknown, ProjectMemoryStateV1::Unknown),
        ] {
            assert_eq!(ProjectMemoryStateV1::from_wire(state), expected);
        }
    }

    #[test]
    fn the_builder_opts_in_to_this_feature_only() {
        let builder = RemoteHarwness::builder();
        assert!(!builder.project_memory);
        let builder = builder.with_project_memory();
        assert!(builder.project_memory);
        assert!(!builder.session_views && !builder.session_management);
    }

    #[tokio::test]
    async fn without_the_grant_nothing_is_sent() -> TestResult {
        let (client, requests) = client(false, []);
        let own = memory(&client.origin)?;
        let denied = |error: Option<SdkError>| {
            assert!(matches!(
                error,
                Some(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied))
            ));
        };
        denied(client.project_memory_v1("notes", None).await.err());
        denied(client.project_memory_sources_v1(&own).await.err());
        denied(
            client
                .create_project_v1(&NewProjectV1::new("r-1", "Notes"))
                .await
                .err(),
        );
        denied(
            client
                .update_project_memory_v1(&own, &general_on())
                .await
                .err(),
        );
        denied(
            client
                .relink_project_memory_v1(&own, ProjectFolderDecisionV1::Moved)
                .await
                .err(),
        );
        denied(
            client
                .delete_project_memory_v1(&own, "Notes", false)
                .await
                .err(),
        );
        assert!(sent(&requests)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn values_of_another_client_are_refused_before_any_request() -> TestResult {
        let (client, requests) = client(true, []);
        let foreign = RemoteSource::local();
        let own = memory(&client.origin)?;
        let other = memory(&foreign)?;
        let refused = |error: Option<SdkError>| {
            assert!(matches!(error, Some(SdkError::ForeignSessionSource)));
        };
        refused(client.project_memory_sources_v1(&other).await.err());
        refused(
            client
                .update_project_memory_v1(&other, &general_on())
                .await
                .err(),
        );
        refused(
            client
                .relink_project_memory_v1(&other, ProjectFolderDecisionV1::Moved)
                .await
                .err(),
        );
        refused(
            client
                .delete_project_memory_v1(&other, "Notes", false)
                .await
                .err(),
        );
        let selection = ProjectMemoryUpdateV1 {
            sources: Some(vec![pin(&client.origin)?, pin(&foreign)?]),
            ..ProjectMemoryUpdateV1::default()
        };
        refused(
            client
                .update_project_memory_v1(&own, &selection)
                .await
                .err(),
        );
        let challenge: wire::ProjectMemoryChallenge =
            serde_json::from_value(question("c3")["challenge"].clone())?;
        refused(
            client
                .confirm_project_creation_v1(PendingProjectCreationV1 {
                    origin: foreign.clone(),
                    params: Box::new(NewProjectV1::new("r-1", "Notes").params),
                    challenge: challenge.clone(),
                })
                .await
                .err(),
        );
        refused(
            client
                .confirm_project_memory_change_v1(PendingProjectMemoryChangeV1 {
                    origin: foreign,
                    change: Box::new(Change::Relink(wire::ProjectMemoryRelinkParams {
                        project_key: "notes".into(),
                        project_id: wire::ProjectId::parse(&"a1".repeat(16))
                            .map_err(session_error)?,
                        expected_revision: 3,
                        decision: wire::ProjectFolderDecision::Moved,
                        confirmation: None,
                    })),
                    challenge,
                })
                .await
                .err(),
        );
        assert!(sent(&requests)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn an_invalid_request_is_refused_without_its_value() -> TestResult {
        let (client, requests) = client(true, []);
        let own = memory(&client.origin)?;
        let mut ordinary = own.clone();
        ordinary.view = Box::new(serde_json::from_value(json!({
            "project_key": "notes", "label": "Notes", "revision": 0, "state": "ordinary"
        }))?);
        let errors = [
            client.project_memory_v1("private\n", None).await.err(),
            client
                .create_project_v1(&NewProjectV1::new("r-1", " private "))
                .await
                .err(),
            client
                .update_project_memory_v1(&own, &ProjectMemoryUpdateV1::default())
                .await
                .err(),
            client
                .relink_project_memory_v1(&ordinary, ProjectFolderDecisionV1::Moved)
                .await
                .err(),
            client.delete_project_memory_v1(&own, "", false).await.err(),
            client
                .delete_project_memory_v1(&ordinary, "Notes", false)
                .await
                .err(),
        ];
        for error in errors {
            let Some(SdkError::InvalidInput { field, reason }) = error else {
                return Err("expected an input error".into());
            };
            assert_eq!(field, "project_memory");
            assert!(!reason.contains("private"));
        }
        assert!(sent(&requests)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_change_is_confirmed_only_by_the_caller_and_unchanged() -> TestResult {
        let applied = json!({"result": "applied", "memory": isolated(4)});
        let (client, requests) = client(true, [question("c3"), question("e5"), applied]);
        let own = memory(&client.origin)?;
        let selection = ProjectMemoryUpdateV1 {
            read_projects: Some(true),
            sources: Some(vec![pin(&client.origin)?]),
            ..ProjectMemoryUpdateV1::default()
        };
        let ProjectMemoryChangeV1::ConfirmationRequired(pending) =
            client.update_project_memory_v1(&own, &selection).await?
        else {
            return Err("the host's question must reach the caller".into());
        };
        assert_eq!(pending.expires_at(), "2026-12-22T00:00:00Z");
        let first = sent(&requests)?;
        assert_eq!(first.len(), 1, "nothing confirms itself");
        let request = first[0].1.clone();
        assert!(request.get("confirmation").is_none());

        // The host asks again: that is a new question for the owner.
        let ProjectMemoryChangeV1::ConfirmationRequired(pending) =
            client.confirm_project_memory_change_v1(pending).await?
        else {
            return Err("the second question must reach the caller".into());
        };
        assert_eq!(sent(&requests)?.len(), 2);
        let ProjectMemoryChangeV1::Applied(memory) =
            client.confirm_project_memory_change_v1(pending).await?
        else {
            return Err("the confirmed change must be applied".into());
        };
        assert_eq!(memory.revision(), 4);
        assert_eq!(
            sent(&requests)?,
            [
                ("project_memory_update", request.clone()),
                ("project_memory_update", confirmed(&request, "c3")),
                ("project_memory_update", confirmed(&request, "e5")),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_creation_is_confirmed_with_the_identical_request() -> TestResult {
        let created = json!({"result": "created", "memory": isolated(1), "session_id": "s1"});
        let (client, requests) = client(true, [question("c3"), created]);
        let project = NewProjectV1::new("r-1", "Notes").with_isolated_memory(IsolatedMemoryV1 {
            read_general: true,
            ..IsolatedMemoryV1::default()
        });
        let ProjectCreationV1::ConfirmationRequired(pending) =
            client.create_project_v1(&project).await?
        else {
            return Err("the host's question must reach the caller".into());
        };
        let ProjectCreationV1::Created { memory, session } =
            client.confirm_project_creation_v1(pending).await?
        else {
            return Err("the confirmed project must be created".into());
        };
        assert_eq!(memory.workspace_key(), "notes");
        assert_eq!(memory.state(), ProjectMemoryStateV1::Isolated);
        assert!(session.is_some_and(|session| session.source() == client.source()));
        let request = json!({
            "request_id": "r-1", "name": "Notes", "memory": "isolated", "read_general": true
        });
        assert_eq!(
            sent(&requests)?,
            [
                ("project_create", request.clone()),
                ("project_create", confirmed(&request, "c3")),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_unknown_outcome_stays_unknown_after_one_request() -> TestResult {
        let unknown = || [json!({"result": "unknown"})];
        let (creating, requests) = client(true, unknown());
        assert!(matches!(
            creating
                .create_project_v1(&NewProjectV1::new("r-1", "Notes"))
                .await?,
            ProjectCreationV1::Unknown
        ));
        assert_eq!(sent(&requests)?.len(), 1);

        let (relinking, requests) = client(true, unknown());
        let own = memory(&relinking.origin)?;
        assert!(matches!(
            relinking
                .relink_project_memory_v1(&own, ProjectFolderDecisionV1::Separate)
                .await?,
            ProjectMemoryChangeV1::Unknown
        ));
        assert_eq!(sent(&requests)?.len(), 1);

        // The typed name reaches the host as typed, never as the label.
        let (deleting, requests) = client(true, unknown());
        let own = memory(&deleting.origin)?;
        assert!(matches!(
            deleting
                .delete_project_memory_v1(&own, " notes", false)
                .await?,
            ProjectMemoryChangeV1::Unknown
        ));
        let deletes = sent(&requests)?;
        assert_eq!(deletes.len(), 1);
        assert_eq!(deletes[0].1["name"], " notes");
        Ok(())
    }

    #[tokio::test]
    async fn missing_statements_stay_missing() -> TestResult {
        let locked = json!({
            "project_key": "notes", "label": "Notes", "project_id": "a1".repeat(16),
            "revision": 3, "state": "locked"
        });
        let mut counted = isolated(3);
        counted["unknown_origin_entries"] = json!(0);
        let (client, _) = client(true, [locked, counted]);
        let memory = client.project_memory_v1("notes", None).await?;
        assert_eq!(memory.state(), ProjectMemoryStateV1::Locked);
        assert_eq!(memory.settings(), None);
        assert_eq!(memory.unknown_origin_entries(), None);
        let memory = client.project_memory_v1("notes", None).await?;
        assert_eq!(memory.unknown_origin_entries(), Some(0));
        assert!(memory.settings().is_some_and(|settings| {
            settings.read_general && !settings.include_unknown_origin
        }));
        Ok(())
    }

    #[tokio::test]
    async fn a_listed_source_equals_its_selected_pin() -> TestResult {
        let released = json!({"sources": [
            {"project_id": "d4".repeat(16), "label": "Garden", "release_epoch": 2}
        ]});
        let (client, requests) = client(true, [released]);
        let mut own = memory(&client.origin)?;
        own.view.selected = vec![pin(&client.origin)?.selection];
        let sources = client.project_memory_sources_v1(&own).await?;
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].label, "Garden");
        assert!(own.selected() == [sources[0].pin.clone()]);
        assert_eq!(
            sent(&requests)?,
            [("project_memory_sources", json!({"project_key": "notes"}))]
        );
        Ok(())
    }
}
