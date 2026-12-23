//! The conversations of a personal assistant in projects with their own
//! memory. Every assistant has its own part of a project, bound to its verified
//! instance directory. The selection of a project or thread is never a grant:
//! owner, instance, share roots, registry and part are read again on each call.
//! What does not fit is refused and never replaced by another conversation.

mod facts;
mod instances;
mod ledger;
mod sources;
#[cfg(test)]
pub(crate) mod tests;
mod tools;
mod turn;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_home::{
    ProjectMemoryError, ProjectMemoryState as MemoryState, ProjectRecord, ResolvedHomeContext,
    SessionBinding, UiaPrincipal, project_registry::start_empty_part,
};
use harw_protocol::{
    project_memory::{PartId, ProjectId, ProjectMemorySettings, ProjectMemoryState},
    uia::{AssistantInstanceKey, AssistantThreadId},
};
use harw_session_host::{
    HostError,
    index::{DENIED_PROJECT_MEMORY, ShareMode},
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord, ThreadKey},
};
use harw_session_store::{TranscriptStore, session_part};
use harw_types::{ContentDigest, SessionId, ThreadId};

pub(crate) use instances::HostedAssistants;
pub(crate) use tools::ProjectTools;
pub(crate) use turn::ProjectTurn;

use self::{ledger::LedgerFile, turn::Counted};
use crate::{
    personal_uia_provision::{open_private, private_child},
    profile_index::{
        HOSTED_TRANSCRIPTS, ProjectScope, canonical_share_roots, wire_label, wire_project,
        within_roots,
    },
    session_serve_remote::remote_state_dir_for_profile,
};

const PRINCIPAL_DOMAIN: &[u8] = b"harw.personal-uia.project-principal/v1\0";

/// The principal of one assistant for its project parts. It covers the complete
/// instance key, so the same instance ID of another owner or tenant differs.
/// The encoding is permanent: a change would move every existing part.
///
/// # Errors
/// Refuses a key with an invalid scope.
pub(crate) fn assistant_principal(key: &AssistantInstanceKey) -> Result<UiaPrincipal, HostError> {
    let invalid = || HostError::Protocol("invalid personal UIA scope".into());
    let scope = &key.scope;
    scope.validate().map_err(|_| invalid())?;
    let mut bytes = PRINCIPAL_DOMAIN.to_vec();
    for field in [
        scope.issuer.as_str().as_bytes(),
        scope.issuer_key_fingerprint.as_slice(),
        scope.tenant.as_str().as_bytes(),
        scope.user_id.as_bytes(),
        key.instance_id.as_str().as_bytes(),
    ] {
        bytes.extend((field.len() as u64).to_le_bytes());
        bytes.extend(field);
    }
    UiaPrincipal::hosted(ContentDigest::of(&bytes).to_string()).map_err(|_| invalid())
}

/// What the host shares now, and which assistants it has. Read again on each
/// call, so a changed setting needs no restart.
pub(crate) struct SharedProjects {
    assistants: HostedAssistants,
    roots: Vec<PathBuf>,
}

impl SharedProjects {
    /// `None` while the sharing of the host is not `continue`: then there is no
    /// project.
    ///
    /// # Errors
    /// `Storage` if the configuration cannot be read. That is never a missing
    /// restriction.
    pub(crate) fn current(home: &Path, remote_dir: &Path) -> Result<Option<Self>, HostError> {
        let unreadable = || HostError::Storage("sharing configuration unreadable".into());
        let profile = harw_home::active_profile_name(home);
        if remote_state_dir_for_profile(home, &profile).map_err(|_| unreadable())? != remote_dir {
            return Err(unreadable());
        }
        let profile_dir = harw_home::profile_dir(home, &profile).map_err(|_| unreadable())?;
        let config = harw_config::discover_config(&[home.to_path_buf(), profile_dir])
            .map_err(|_| unreadable())?;
        let share = crate::session_listener::plan(&config.harness.session_listener)
            .map_err(|_| unreadable())?
            .share;
        Ok(match (share.mode, share.tenant) {
            (ShareMode::Continue, Some(tenant)) => Some(Self {
                assistants: HostedAssistants::new(home, remote_dir.to_path_buf(), tenant),
                roots: share.roots,
            }),
            _ => None,
        })
    }

    pub(crate) fn visit<'a>(
        &'a self,
        record: &'a PersonalUiaRecord,
        member: &'a VerifiedUserMembership,
    ) -> ProjectVisit<'a> {
        ProjectVisit {
            assistants: &self.assistants,
            share_roots: &self.roots,
            record,
            member,
        }
    }
}

/// What the caller wants to do with a conversation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProjectAccess {
    /// Also a kept conversation of a deleted part.
    Read,
    Turn,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProjectRefusal {
    /// The one answer for unknown, foreign, ordinary and unshared projects.
    Unknown,
    Locked,
    Deleting,
    Deleted,
    Unavailable,
}

pub(crate) enum ProjectOutcome<T> {
    Ready(T),
    /// Nothing changed. The project has this revision.
    Conflict(u64),
    Refused(ProjectRefusal),
}

/// One project as the assistant sees it, in wire types.
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct ProjectEntry {
    pub(crate) project_id: ProjectId,
    pub(crate) part_id: PartId,
    /// Always the thread of exactly this part.
    pub(crate) thread: AssistantThreadId,
    pub(crate) label: String,
    pub(crate) revision: u64,
    pub(crate) state: ProjectMemoryState,
    /// Exactly for an isolated memory the host verified.
    pub(crate) settings: Option<ProjectMemorySettings>,
}

impl ProjectEntry {
    fn of(scope: &ProjectScope, record: &ProjectRecord) -> Result<Self, HostError> {
        let project_id = wire_project(&record.id).ok_or_else(registry_unreadable)?;
        let part_id = PartId::parse(record.part_id(&scope.principal).as_str())
            .map_err(|_| registry_unreadable())?;
        let state = scope.state_of(record);
        Ok(Self {
            thread: AssistantThreadId::for_project(&part_id),
            label: wire_label(&record.name, project_id.as_str()),
            revision: record.revision,
            settings: scope.settings(record, state),
            state,
            project_id,
            part_id,
        })
    }

    /// `None` only for a memory that can be used now.
    fn refusal(&self) -> Option<ProjectRefusal> {
        match self.state {
            ProjectMemoryState::Isolated => None,
            ProjectMemoryState::Locked => Some(ProjectRefusal::Locked),
            ProjectMemoryState::Deleting => Some(ProjectRefusal::Deleting),
            ProjectMemoryState::Deleted => Some(ProjectRefusal::Deleted),
            _ => Some(ProjectRefusal::Unavailable),
        }
    }
}

/// A conversation that is bound to exactly one part.
pub(crate) struct ProjectConversation {
    pub(crate) project_id: ProjectId,
    pub(crate) part_id: PartId,
    pub(crate) thread: AssistantThreadId,
    pub(crate) session: SessionId,
    pub(crate) label: String,
    /// `None` only for reading the kept conversation of a deleted part: there
    /// is no usable memory.
    pub(crate) context: Option<Arc<ResolvedHomeContext>>,
    transcripts: PathBuf,
}

impl ProjectConversation {
    /// Whether the conversation still belongs to exactly this part and its
    /// memory did not change. It does not check the owner again: a caller that
    /// also needs the current ownership calls [`ProjectVisit::resolve`].
    ///
    /// # Errors
    /// `Denied` for every deviation.
    pub(crate) fn recheck(&self) -> Result<(), HostError> {
        match session_part(&self.transcripts, &self.session) {
            Ok(Some(part)) if part.as_str() == self.part_id.as_str() => {}
            _ => return Err(denied()),
        }
        match &self.context {
            Some(context) => harw_runtime::recheck(context).map_err(|_| denied()),
            None => Ok(()),
        }
    }
}

/// The projects of one assistant for one verified member.
pub(crate) struct ProjectVisit<'a> {
    pub(crate) assistants: &'a HostedAssistants,
    /// The shared folders of the host. Empty means no restriction.
    pub(crate) share_roots: &'a [PathBuf],
    pub(crate) record: &'a PersonalUiaRecord,
    pub(crate) member: &'a VerifiedUserMembership,
}

impl ProjectVisit<'_> {
    /// The scope of this assistant, `None` if it does not belong to the member
    /// or is not hosted here for the owner. Only tenant and user are compared:
    /// the local owner is a synthetic member without an enrolled device.
    fn own(&self) -> Result<Option<ProjectScope>, HostError> {
        let key = &self.record.instance;
        if self.member.tenant != key.scope.tenant || self.member.user_id != key.scope.user_id {
            return Ok(None);
        }
        let found = match self.assistants.find(&key.instance_id) {
            Ok(found) if found.key == *key => found,
            Ok(_) | Err(HostError::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        ProjectScope::hosted(
            self.assistants.home(),
            found.principal,
            found.directory,
            found.key.instance_id,
        )
        // The active profile can have changed since the start of the host.
        .filter(|scope| scope.profile == self.assistants.profile())
        .map(Some)
        .ok_or_else(registry_unreadable)
    }

    /// All projects with their own memory inside the share roots.
    fn isolated(&self, scope: &ProjectScope) -> Result<Vec<ProjectRecord>, HostError> {
        let roots = canonical_share_roots(self.share_roots);
        let mut records = scope.records().map_err(|_| registry_unreadable())?;
        records
            .retain(|record| record.is_isolated() && within_roots(&roots, &record.canonical_root));
        Ok(records)
    }

    fn lookup(
        &self,
        project: &ProjectId,
    ) -> Result<Option<(ProjectScope, ProjectRecord)>, HostError> {
        let Some(scope) = self.own()? else {
            return Ok(None);
        };
        let record = self
            .isolated(&scope)?
            .into_iter()
            .find(|record| record.id.as_str() == project.as_str());
        Ok(record.map(|record| (scope, record)))
    }

    /// Every project this assistant could work in, also a locked or deleted
    /// one. The registry admits at most 64, so nothing is cut.
    ///
    /// # Errors
    /// `Storage` if the registry cannot be read. That is never an empty list.
    pub(crate) fn list(&self) -> Result<Vec<ProjectEntry>, HostError> {
        let Some(scope) = self.own()? else {
            return Ok(Vec::new());
        };
        self.isolated(&scope)?
            .iter()
            .map(|record| ProjectEntry::of(&scope, record))
            .collect()
    }

    /// Open the one conversation of this assistant in `project`. Every step can
    /// repeat, so another call completes an interrupted one. The caller holds
    /// the shared lock of `catalog`, as for a named thread. `live` confirms the
    /// authority directly before the first write.
    ///
    /// # Errors
    /// `Revoked` if `live` fails, with nothing written. `Storage` if a step
    /// afterwards failed.
    pub(crate) fn open(
        &self,
        catalog: &PersonalUiaCatalog,
        project: &ProjectId,
        live: &dyn Fn() -> bool,
    ) -> Result<ProjectOutcome<ProjectConversation>, HostError> {
        let refused = |reason| Ok(ProjectOutcome::Refused(reason));
        let Some((scope, project)) = self.lookup(project)? else {
            return refused(ProjectRefusal::Unknown);
        };
        let entry = ProjectEntry::of(&scope, &project)?;
        if let Some(reason) = entry.refusal() {
            return refused(reason);
        }
        let part = project.part_id(&scope.principal);
        let thread = ThreadId::from_str(entry.thread.as_str());
        let session = ThreadKey::of(self.record, &thread)?.session();
        let transcripts = scope.hosted_transcripts();
        let binding = harw_runtime::session_binding(&transcripts, &session);
        let usable = match &binding {
            SessionBinding::New => true,
            SessionBinding::Part(bound) => *bound == part,
            _ => false,
        };
        let context = usable
            .then(|| isolated_context(&scope, &project, binding))
            .flatten();
        let Some(context) = context else {
            return refused(ProjectRefusal::Unavailable);
        };
        if !live() {
            return Err(HostError::Revoked);
        }
        open_private(&scope.part_base)
            .and_then(|base| private_child(&base, HOSTED_TRANSCRIPTS))
            .map_err(|_| not_opened())?;
        // Writes `part.v1` before anything else in the part.
        harw_runtime::prepare_project_home(&context).map_err(|_| not_opened())?;
        harw_runtime::bind_new_session(&context, &transcripts, &session)
            .map_err(|_| not_opened())?;
        let reserved = catalog
            .reserve_thread_session(self.record, &thread)
            .map_err(|_| not_opened())?;
        if reserved != session {
            return Err(not_opened());
        }
        // Without this the first turn would take the conversation for an old
        // one. Only a conversation without a message gets it here.
        LedgerFile::of(&context, &session)
            .and_then(|ledger| {
                ledger.create_empty(|| Ok(Counted::of(&transcripts, &session)?.items == 0))
            })
            .map_err(|_| not_opened())?;
        Ok(ProjectOutcome::Ready(ProjectConversation {
            project_id: entry.project_id,
            part_id: entry.part_id,
            thread: entry.thread,
            session,
            label: entry.label,
            context: Some(Arc::new(context)),
            transcripts,
        }))
    }

    /// Start an empty memory with all switches off after a delete. It does not
    /// open the conversation. If the part itself could not be created, a later
    /// [`Self::open`] does that.
    ///
    /// # Errors
    /// `Revoked` if `live` fails, with nothing written. `Storage` if the change
    /// may be incomplete.
    pub(crate) fn start_empty(
        &self,
        project: &ProjectId,
        expected_revision: u64,
        live: &dyn Fn() -> bool,
    ) -> Result<ProjectOutcome<ProjectEntry>, HostError> {
        let refused = |reason| Ok(ProjectOutcome::Refused(reason));
        let Some((scope, project)) = self.lookup(project)? else {
            return refused(ProjectRefusal::Unknown);
        };
        match ProjectEntry::of(&scope, &project)?.refusal() {
            Some(ProjectRefusal::Deleted) => {}
            reason => return refused(reason.unwrap_or(ProjectRefusal::Unavailable)),
        }
        let part = harw_memory::PartId::parse(project.part_id(&scope.principal).as_str());
        let owner = harw_memory::ProjectId::parse(project.id.as_str());
        let (Ok(part), Ok(owner)) = (part, owner) else {
            return Err(registry_unreadable());
        };
        if !live() {
            return Err(HostError::Revoked);
        }
        let started = start_empty_part(
            &scope.home,
            &project.id,
            &scope.principal,
            expected_revision,
        );
        let project = match started {
            Ok(project) => project,
            Err(ProjectMemoryError::RevisionConflict { actual, .. }) => {
                return Ok(ProjectOutcome::Conflict(actual));
            }
            Err(ProjectMemoryError::OperationPending) => {
                return refused(ProjectRefusal::Locked);
            }
            Err(ProjectMemoryError::UnknownProject) => {
                return refused(ProjectRefusal::Unknown);
            }
            Err(ProjectMemoryError::PartNotActive) => {
                return refused(ProjectRefusal::Unavailable);
            }
            Err(_) => return Err(not_opened()),
        };
        scope
            .part_store()
            .create(&part, &owner)
            .map_err(|_| not_opened())?;
        ProjectEntry::of(&scope, &project).map(ProjectOutcome::Ready)
    }

    /// The opened conversation behind a thread. Creates nothing, and never
    /// returns the canonical or a named conversation.
    ///
    /// # Errors
    /// `NotFound` if there is no such conversation for this member. `Denied` if
    /// it exists but cannot be verified or used that way now.
    pub(crate) fn resolve(
        &self,
        thread: &AssistantThreadId,
        access: ProjectAccess,
    ) -> Result<ProjectConversation, HostError> {
        let wanted = thread.project_part().ok_or(HostError::NotFound)?;
        let scope = self.own()?.ok_or(HostError::NotFound)?;
        let record = self
            .isolated(&scope)
            .map_err(|_| denied())?
            .into_iter()
            .find(|record| record.part_id(&scope.principal).as_str() == wanted.as_str())
            .ok_or(HostError::NotFound)?;
        let entry = ProjectEntry::of(&scope, &record).map_err(|_| denied())?;
        let session =
            ThreadKey::of(self.record, &ThreadId::from_str(entry.thread.as_str()))?.session();
        let transcripts = scope.hosted_transcripts();
        match session_part(&transcripts, &session) {
            Ok(Some(part)) if part.as_str() == wanted.as_str() => {}
            Ok(_) => return Err(HostError::NotFound),
            Err(_) => return Err(denied()),
        }
        let context = match entry.state {
            // After an interrupted new start the part file is still the deleted
            // one. The next `open` completes that.
            ProjectMemoryState::Isolated
                if access == ProjectAccess::Turn && !in_service(&scope, &entry) =>
            {
                return Err(denied());
            }
            ProjectMemoryState::Isolated => {
                let binding = SessionBinding::Part(record.part_id(&scope.principal));
                let context = isolated_context(&scope, &record, binding).ok_or_else(denied)?;
                Some(Arc::new(context))
            }
            ProjectMemoryState::Deleted if access == ProjectAccess::Read => {
                kept(&transcripts, &session)
                    .then_some(())
                    .ok_or(HostError::NotFound)?;
                None
            }
            _ => return Err(denied()),
        };
        Ok(ProjectConversation {
            project_id: entry.project_id,
            part_id: entry.part_id,
            thread: entry.thread,
            session,
            label: entry.label,
            context,
            transcripts,
        })
    }
}

/// The memory of exactly this part of `record`, `None` for everything else.
fn isolated_context(
    scope: &ProjectScope,
    record: &ProjectRecord,
    session: SessionBinding,
) -> Option<ResolvedHomeContext> {
    let mut request = scope.request(&record.canonical_root)?;
    request.session = session;
    let context = harw_runtime::resolve_home_context(&request, &scope.profile).ok()?;
    let memory = &context.memory;
    let exact = memory.state() == MemoryState::Isolated
        && memory.project() == Some(&record.id)
        && memory.part() == Some(&record.part_id(&scope.principal));
    exact.then_some(context)
}

/// Whether the part file itself says that the part is in use. The registry alone
/// does not show that.
fn in_service(scope: &ProjectScope, entry: &ProjectEntry) -> bool {
    harw_memory::PartId::parse(entry.part_id.as_str())
        .and_then(|part| scope.part_store().load(&part))
        .is_ok_and(|part| {
            part.is_some_and(|part| {
                part.state() == harw_memory::PartState::Active
                    && part.project().as_str() == entry.project_id.as_str()
            })
        })
}

/// Whether the owner kept this conversation when the part was deleted.
fn kept(transcripts: &Path, session: &SessionId) -> bool {
    TranscriptStore::new(transcripts)
        .transcript_path(session)
        .is_ok_and(|path| std::fs::symlink_metadata(path).is_ok_and(|found| found.is_file()))
}

fn denied() -> HostError {
    HostError::Denied(DENIED_PROJECT_MEMORY.into())
}

fn registry_unreadable() -> HostError {
    HostError::Storage("project registry unreadable".into())
}

fn not_opened() -> HostError {
    HostError::Storage("project conversation was not completed".into())
}
