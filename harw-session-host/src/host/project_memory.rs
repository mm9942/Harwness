//! Admission of projects with their own memory. The index owns the projects;
//! this module decides who may ask, whether the owner confirmed exactly this
//! change, and whether a change may be written at this very moment.
//!
//! A connection without the feature never learns that such a project or one of
//! its chats exists: every gate here answers as if there were none. The
//! SessionQuery and Attachments visits have a feature of their own that only
//! shows them; JobEvents and JobControl use it for the jobs of these projects.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use harw_protocol::channel::{ClientChannel, PROJECT_MEMORY_VISITS_V1};
use harw_protocol::methods::{
    METHOD_PROJECT_CREATE, METHOD_PROJECT_MEMORY_DELETE, METHOD_PROJECT_MEMORY_RELINK,
    METHOD_PROJECT_MEMORY_UPDATE,
};
use harw_protocol::project_memory::{
    PROJECT_MEMORY_WIRE_MINOR, PartId, ProjectConfirmation, ProjectCreateParams,
    ProjectCreateResult, ProjectMemoryBadge, ProjectMemoryChallenge, ProjectMemoryChange,
    ProjectMemoryDeleteParams, ProjectMemoryRelinkParams, ProjectMemorySourcesResult,
    ProjectMemoryTarget, ProjectMemoryUpdateParams, ProjectMemoryView,
};
use harw_protocol::session_wire::{PageParams, ProjectsParams, features};
use harw_protocol::{
    ClientCaps, FrameEnvelope, HostedState, PortError, SessionEvent, SessionFrame,
};
use harw_session_store::{meta, session_part};
use harw_types::{PermissionTier, PrincipalKind, SessionId};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::{
    HostConnection, HostError, HostInner, ProfileRow, ProfileShare, ShareMode, Slot, SlotState,
};
use crate::index::{
    Admitted, ProfilePage, ProjectMemoryAuthority, ProjectMemoryOutcome, ProjectPage,
    ResolvedProject,
};

/// Open confirmations per connection; the oldest gives way.
const MAX_CHALLENGES: usize = 8;
const CHALLENGE_LIFETIME: Duration = Duration::from_secs(120);
const DIGEST_DOMAIN: &[u8] = b"harw project memory confirmation v1\0";

const DENIED_FEATURE: &str = "project memory not negotiated";
const DENIED_MOVE: &str =
    "a chat cannot move into or out of a project with its own memory; start a new chat there";
const BUSY_REQUEST: &str = "another project memory request is running";
const BUSY_CHAT: &str = "a chat of this project is still running";
const CLOSED_WITH_PROJECT: &str = "deleted with its project";

/// Feature state of one connection.
pub(super) struct Visit {
    granted: AtomicBool,
    /// One request at a time.
    permit: Arc<Semaphore>,
    challenges: Mutex<Vec<Challenge>>,
}

impl Default for Visit {
    fn default() -> Self {
        Self {
            granted: AtomicBool::new(false),
            permit: Arc::new(Semaphore::new(1)),
            challenges: Mutex::new(Vec::new()),
        }
    }
}

/// One change the owner was asked to confirm.
struct Challenge {
    token: ProjectConfirmation,
    digest: [u8; 32],
    expires: Instant,
}

impl Visit {
    fn issue(&self, digest: [u8; 32], now: Instant) -> Result<ProjectMemoryChallenge, HostError> {
        let failed = || HostError::Storage("project confirmation could not be issued".into());
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| failed())?;
        let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let token = ProjectConfirmation::try_from(token).map_err(|_| failed())?;
        let expires_at = jiff::Timestamp::now()
            .checked_add(CHALLENGE_LIFETIME)
            .map_err(|_| failed())?;
        let mut open = self.challenges.lock().map_err(|_| failed())?;
        open.retain(|entry| entry.expires > now);
        if open.len() >= MAX_CHALLENGES {
            open.remove(0);
        }
        open.push(Challenge {
            token: token.clone(),
            digest,
            expires: now + CHALLENGE_LIFETIME,
        });
        Ok(ProjectMemoryChallenge {
            confirmation: token,
            expires_at,
        })
    }

    /// Whether `token` confirms exactly this request. It is spent either way.
    fn redeem(&self, token: &ProjectConfirmation, digest: &[u8; 32], now: Instant) -> bool {
        let Ok(mut open) = self.challenges.lock() else {
            return false;
        };
        open.retain(|entry| entry.expires > now);
        match open.iter().position(|entry| entry.token == *token) {
            Some(at) => open.remove(at).digest == *digest,
            None => false,
        }
    }
}

/// Binds a confirmation to one method and one request without its token.
fn request_digest(method: &str, params: &impl Serialize) -> Result<[u8; 32], HostError> {
    let request = serde_json::to_vec(params)
        .map_err(|_| HostError::Protocol("invalid project memory request".into()))?;
    let mut hasher = Sha256::new();
    hasher.update(DIGEST_DOMAIN);
    hasher.update(method.as_bytes());
    hasher.update([0]);
    hasher.update(&request);
    Ok(hasher.finalize().into())
}

/// What a change came to. `Unknown`: it may have taken effect.
enum Settled<T> {
    Done(T),
    Confirm(ProjectMemoryChallenge),
    Unknown,
}

/// The authority's method for one kind of change.
type Run<P, T> = fn(
    &dyn ProjectMemoryAuthority,
    &P,
    bool,
    Admitted<'_>,
) -> Result<ProjectMemoryOutcome<T>, HostError>;

/// What the host does with its own chats after a finished change.
type After<P, T> = fn(&HostInner, &ProfileShare, &P, &T);

fn host_error() -> PortError {
    PortError::Transport("host error".into())
}

fn changed_view(change: &ProjectMemoryChange) -> Option<&ProjectMemoryView> {
    match change {
        ProjectMemoryChange::Applied { memory } => Some(memory),
        _ => None,
    }
}

/// A turn runs, waits or is parked here, or the host holds the chat for one.
fn occupied(state: &SlotState) -> bool {
    state.cancel.is_some()
        || state.parked
        || state.arbiter.is_running()
        || state.arbiter.depth() > 0
        || state.lease.is_some()
        || matches!(
            state.record.state,
            HostedState::Running
                | HostedState::Queued { .. }
                | HostedState::WaitingForApproval
                | HostedState::WaitingForChild
        )
}

impl HostInner {
    /// Whether `id` belongs to no part. What cannot be verified counts as bound.
    pub(super) fn is_ordinary_session(&self, id: &SessionId) -> bool {
        self.profile
            .as_ref()
            .is_none_or(|share| matches!(session_part(share.index.sessions_root(), id), Ok(None)))
    }

    fn refresh_after(&self, share: &ProfileShare, change: &ProjectMemoryChange) {
        if let Some(memory) = changed_view(change) {
            self.refresh_project_chats(share, memory);
        }
    }

    /// Forgets the hosted chats of `part` after their files were deleted. A chat
    /// that is in use again keeps its record.
    fn drop_project_chats(&self, share: &ProfileShare, part: &PartId) {
        let root = share.index.sessions_root();
        let mut chats: HashSet<SessionId> = self
            .all_slots()
            .iter()
            .map(|slot| slot.id.clone())
            .collect();
        match self.records.list() {
            Ok(records) => chats.extend(records.into_iter().map(|record| record.session_id)),
            Err(_) => tracing::warn!("session host: records of deleted chats were not listed"),
        }
        chats.retain(|id| {
            matches!(session_part(root, id), Ok(Some(bound)) if bound.as_str() == part.as_str())
        });
        for id in chats {
            if let Some(slot) = self.loaded_slot(&id)
                && !self.close_deleted_chat(&slot)
            {
                tracing::warn!("session host: a deleted chat is in use and was kept");
                continue;
            }
            // Before the slot, so that nobody loads the record once more.
            if !self.remove_chat_record(share, &id) {
                continue;
            }
            if let Ok(mut slots) = self.slots.lock() {
                slots.remove(&id);
            }
            if let Ok(mut creators) = self.execution_creators.lock() {
                creators.remove(&id);
            }
        }
    }

    /// Whether no file of a chat is left that could still be opened. What
    /// cannot be read counts as left.
    fn chat_files_gone(&self, root: &Path, id: &SessionId) -> bool {
        matches!(meta::load(root, id), Ok(None)) && matches!(self.transcripts.head(id), Ok(0))
    }

    /// First what the profile knows about released content in the chat, and
    /// only if its files are provably gone: a chat that still exists would
    /// otherwise treat that content as its own. The record goes last: as long
    /// as it exists, the next start tries again.
    fn remove_chat_record(&self, share: &ProfileShare, id: &SessionId) -> bool {
        if self.chat_files_gone(share.index.sessions_root(), id)
            && let Some(authority) = share.index.project_memory()
            && authority.forget_released_reads(id).is_err()
        {
            tracing::warn!("session host: the released reads of a deleted chat were not removed");
            return false;
        }
        let removed = self
            .records
            .remove_limits(id)
            .and_then(|()| self.records.remove(id));
        if removed.is_err() {
            tracing::warn!("session host: the record of a deleted chat was not removed");
        }
        removed.is_ok()
    }

    /// Forgets chats whose files were deleted with their project while this
    /// host could not follow: the deletion was interrupted, or another process
    /// did it. Runs once before the first connection.
    ///
    /// The metadata of a bound chat is written before its record. So a record
    /// without metadata and without any message belongs to a deleted chat. That
    /// also holds after the project was started again, empty. A chat that was
    /// kept has its metadata. Whatever cannot be read keeps its record.
    pub(super) fn forget_deleted_project_chats(&self) {
        let Some(share) = &self.profile else {
            return;
        };
        let root = share.index.sessions_root();
        let Ok(records) = self.records.list() else {
            tracing::warn!("session host: records of deleted chats were not listed");
            return;
        };
        for record in records {
            let id = &record.session_id;
            if matches!(session_part(root, id), Ok(Some(_))) && self.chat_files_gone(root, id) {
                self.remove_chat_record(share, id);
            }
        }
    }

    /// Ends the chat for everyone who still holds its slot. `false` if it is in
    /// use; nothing was changed then.
    fn close_deleted_chat(&self, slot: &Slot) -> bool {
        let Ok(mut state) = slot.lock() else {
            return false;
        };
        if occupied(&state) || self.driver.has_running_agents(&slot.id) {
            return false;
        }
        if self.forget_driver_state(&slot.id).is_err() {
            tracing::warn!("session host: chat context of a deleted chat was not dropped");
        }
        state.core_dropped();
        state.background_ready = false;
        state.set_state(HostedState::Closed);
        // From here on no holder of this slot can save the record again.
        state.ephemeral = true;
        let cursor = state.head_cursor();
        for entry in state.attachments.drain(..) {
            entry.queue.close(Some(FrameEnvelope {
                session_id: slot.id.clone(),
                cursor,
                frame: SessionFrame::Session(SessionEvent::SessionClosed {
                    session_id: slot.id.clone(),
                    reason: Some(CLOSED_WITH_PROJECT.into()),
                }),
            }));
        }
        true
    }

    /// Idle chats of a changed project, and those that ever read from it,
    /// rebuild their context with the next turn. A running one checks the
    /// project again before its next step. While a chat is in use or its child
    /// agents run, its context stays and is rebuilt afterwards. A chat whose
    /// reading cannot be verified counts as a reader.
    fn refresh_project_chats(&self, share: &ProfileShare, memory: &ProjectMemoryView) {
        let root = share.index.sessions_root();
        for slot in self.all_slots() {
            let own = match session_part(root, &slot.id) {
                Ok(Some(part)) => memory
                    .part_id
                    .as_ref()
                    .is_some_and(|changed| changed.as_str() == part.as_str()),
                Ok(None) => share.index.row(&slot.id).ok().flatten().is_some_and(|row| {
                    row.project_key.as_deref() == Some(memory.project_key.as_str())
                }),
                Err(_) => false,
            };
            // Only a project with its own memory has readers. Reads files, so
            // it comes before the lock of the slot.
            let affected = own
                || (memory.part_id.is_some()
                    && share
                        .index
                        .project_memory()
                        .is_none_or(|authority| authority.reads_released(&slot.id, memory)));
            if !affected {
                continue;
            }
            let Ok(mut state) = slot.lock() else { continue };
            // Dropping the core now would end its turn, approval or children.
            if occupied(&state) || self.driver.has_running_agents(&slot.id) {
                state.core_outdated = true;
                continue;
            }
            if self.forget_driver_state(&slot.id).is_err() {
                tracing::warn!("session host: chat context of a changed project was not dropped");
            }
            state.core_dropped();
        }
    }

    /// # Errors
    /// [`HostError::Busy`] while a loaded chat of `part` is not idle.
    fn check_project_chats_idle(
        &self,
        share: &ProfileShare,
        part: &PartId,
    ) -> Result<(), HostError> {
        let root = share.index.sessions_root();
        for slot in self.all_slots() {
            let belongs = match session_part(root, &slot.id) {
                Ok(bound) => bound.is_some_and(|bound| bound.as_str() == part.as_str()),
                // It may be one of them.
                Err(_) => true,
            };
            if !belongs {
                continue;
            }
            let state = slot.lock()?;
            if occupied(&state) || self.driver.has_running_agents(&slot.id) {
                return Err(HostError::Busy(BUSY_CHAT.into()));
            }
        }
        Ok(())
    }
}

impl HostConnection {
    /// Whether the caller owns the projects of a shared profile and may change
    /// something there.
    fn project_memory_owner(&self, caps: ClientCaps, wire_minor: u32) -> bool {
        caps.steer && self.project_memory_reader(caps, wire_minor)
    }

    /// Whether the caller owns the projects of a shared profile. Takes the caps
    /// as a parameter because hello holds the `granted` lock while it filters
    /// the features.
    fn project_memory_reader(&self, caps: ClientCaps, wire_minor: u32) -> bool {
        let identity = &self.identity;
        let managed_status = self
            .direct_owner_status
            .as_ref()
            .is_some_and(|binding| binding.managed_stamp().is_some());
        wire_minor >= PROJECT_MEMORY_WIRE_MINOR
            && caps.observe
            && !managed_status
            && identity.principal.kind() == PrincipalKind::Human
            && identity.principal.tier() == PermissionTier::Owner
            && identity.agent.is_none()
            && self
                .host
                .share_for(identity.tenant.as_ref())
                .is_some_and(|share| {
                    share.settings.mode == ShareMode::Continue
                        && share.index.project_memory().is_some()
                })
    }

    /// Whether hello may grant the managing feature. Never on a client-domain
    /// visit. The caps are a parameter as in [`Self::project_memory_owner`].
    pub(super) fn project_memory_available(&self, caps: ClientCaps, wire_minor: u32) -> bool {
        self.ordinary_presence
            && self.client_domain.is_none()
            && self.project_memory_owner(caps, wire_minor)
    }

    /// Which job ledgers this caller may use. A change needs steer as well,
    /// which the overview admits before.
    pub(super) fn job_ledgers(&self) -> Result<crate::overview::JobLedgers, HostError> {
        let caps = self.granted()?;
        Ok(
            if self.project_memory_granted()
                && self.project_memory_reader(caps, PROJECT_MEMORY_WIRE_MINOR)
            {
                crate::overview::JobLedgers::WithProjects
            } else {
                crate::overview::JobLedgers::Profile
            },
        )
    }

    /// Whether hello may grant reading on the four visits, or announce it on an
    /// ordinary connection that also `requested` the managing feature.
    pub(super) fn project_memory_visits_available(
        &self,
        caps: ClientCaps,
        wire_minor: u32,
        requested: &[String],
    ) -> bool {
        match &self.client_domain {
            Some(visit) => match visit.channel {
                ClientChannel::JobEvents => self.project_memory_reader(caps, wire_minor),
                ClientChannel::SessionQuery
                | ClientChannel::Attachments
                | ClientChannel::JobControl => self.project_memory_owner(caps, wire_minor),
                _ => false,
            },
            None => {
                self.ordinary_presence
                    && requested
                        .iter()
                        .any(|name| name == features::PROJECT_MEMORY_V1)
                    && self.project_memory_owner(caps, wire_minor)
            }
        }
    }

    /// Whether the features `granted` at hello show isolated projects on this
    /// connection. The announcement alone shows nothing.
    pub(super) fn project_memory_negotiated(&self, granted: &[String]) -> bool {
        let shown_by = if self.client_domain.is_some() {
            PROJECT_MEMORY_VISITS_V1
        } else {
            features::PROJECT_MEMORY_V1
        };
        granted.iter().any(|name| name == shown_by)
    }

    /// Records the outcome of hello. Losing the feature ends open confirmations.
    pub(super) fn set_project_memory(&self, granted: bool) {
        self.project_memory
            .granted
            .store(granted, Ordering::Release);
        if !granted && let Ok(mut open) = self.project_memory.challenges.lock() {
            open.clear();
        }
    }

    /// Whether isolated projects are visible here. On a client-domain visit this
    /// means reading only.
    pub(super) fn project_memory_granted(&self) -> bool {
        self.project_memory.granted.load(Ordering::Acquire)
    }

    /// Admits the six requests. A client-domain visit is always refused.
    fn admit_project_memory(&self) -> Result<(), HostError> {
        let caps = self.granted()?;
        if !self.project_memory_granted()
            || !self.project_memory_available(caps, PROJECT_MEMORY_WIRE_MINOR)
        {
            return Err(HostError::Denied(DENIED_FEATURE.into()));
        }
        Ok(())
    }

    fn project_memory_share(&self) -> Result<&ProfileShare, HostError> {
        self.host
            .share_for(self.identity.tenant.as_ref())
            .ok_or(HostError::NotFound)
    }

    fn project_memory_permit(&self) -> Result<OwnedSemaphorePermit, HostError> {
        Arc::clone(&self.project_memory.permit)
            .try_acquire_owned()
            .map_err(|_| HostError::Busy(BUSY_REQUEST.into()))
    }

    // -----------------------------------------------------------------------
    // The six requests
    // -----------------------------------------------------------------------

    pub(super) async fn run_project_create(
        &self,
        mut params: ProjectCreateParams,
    ) -> Result<ProjectCreateResult, PortError> {
        self.admit_project_memory()?;
        params.validate()?;
        let confirmation = params.confirmation.take();
        let asked = params.clone();
        let (settled, started) = self
            .change_project_memory(
                METHOD_PROJECT_CREATE,
                params,
                confirmation,
                |authority, params, confirmed, admitted| {
                    authority.create(params, confirmed, admitted)
                },
                |_, _, _, _| {},
            )
            .await?;
        let result = match settled {
            Settled::Done(result) => result,
            Settled::Confirm(challenge) => ProjectCreateResult::ConfirmationRequired { challenge },
            Settled::Unknown => ProjectCreateResult::Unknown,
        };
        match result.validate_for(&asked) {
            Ok(()) => Ok(result),
            Err(_) if started => Ok(ProjectCreateResult::Unknown),
            Err(_) => Err(host_error()),
        }
    }

    pub(super) async fn run_project_memory(
        &self,
        params: ProjectMemoryTarget,
    ) -> Result<ProjectMemoryView, PortError> {
        self.admit_project_memory()?;
        params.validate()?;
        let asked = params.clone();
        let view = self
            .read_project_memory(move |authority| authority.view(&params))
            .await?;
        view.validate_for(&asked).map_err(|_| host_error())?;
        Ok(view)
    }

    pub(super) async fn run_project_memory_sources(
        &self,
        params: ProjectMemoryTarget,
    ) -> Result<ProjectMemorySourcesResult, PortError> {
        self.admit_project_memory()?;
        params.validate()?;
        let sources = self
            .read_project_memory(move |authority| authority.sources(&params))
            .await?;
        sources.validate().map_err(|_| host_error())?;
        Ok(sources)
    }

    pub(super) async fn run_project_memory_update(
        &self,
        mut params: ProjectMemoryUpdateParams,
    ) -> Result<ProjectMemoryChange, PortError> {
        self.admit_project_memory()?;
        params.validate()?;
        let confirmation = params.confirmation.take();
        let target = params.target.clone();
        let expected = params.expected_revision;
        let settled = self
            .change_project_memory(
                METHOD_PROJECT_MEMORY_UPDATE,
                params,
                confirmation,
                |authority, params, confirmed, admitted| {
                    authority.update(params, confirmed, admitted)
                },
                |host, share, _, change| host.refresh_after(share, change),
            )
            .await?;
        finish_change(settled, &target, Some(expected))
    }

    pub(super) async fn run_project_memory_relink(
        &self,
        mut params: ProjectMemoryRelinkParams,
    ) -> Result<ProjectMemoryChange, PortError> {
        self.admit_project_memory()?;
        params.validate()?;
        let confirmation = params.confirmation.take();
        let target = ProjectMemoryTarget {
            project_key: params.project_key.clone(),
            instance_id: None,
        };
        let settled = self
            .change_project_memory(
                METHOD_PROJECT_MEMORY_RELINK,
                params,
                confirmation,
                |authority, params, confirmed, admitted| {
                    authority.relink(params, confirmed, admitted)
                },
                |host, share, _, change| host.refresh_after(share, change),
            )
            .await?;
        finish_change(settled, &target, None)
    }

    pub(super) async fn run_project_memory_delete(
        &self,
        mut params: ProjectMemoryDeleteParams,
    ) -> Result<ProjectMemoryChange, PortError> {
        self.admit_project_memory()?;
        params.validate()?;
        if params.confirmation.is_some() || params.delete_chats {
            // Before the confirmation is spent, so the owner can repeat it. And
            // nobody confirms the deletion of a chat that still runs.
            self.host
                .check_project_chats_idle(self.project_memory_share()?, &params.part_id)?;
        }
        let confirmation = params.confirmation.take();
        let target = params.target.clone();
        let expected = params.expected_revision;
        let settled = self
            .change_project_memory(
                METHOD_PROJECT_MEMORY_DELETE,
                params,
                confirmation,
                |authority, params, confirmed, admitted| {
                    authority.delete(params, confirmed, admitted)
                },
                |host, share, params, change| {
                    host.refresh_after(share, change);
                    if params.delete_chats && changed_view(change).is_some() {
                        host.drop_project_chats(share, &params.part_id);
                    }
                },
            )
            .await?;
        finish_change(settled, &target, Some(expected))
    }

    async fn read_project_memory<T: Send + 'static>(
        &self,
        read: impl FnOnce(&dyn ProjectMemoryAuthority) -> Result<T, HostError> + Send + 'static,
    ) -> Result<T, HostError> {
        let permit = self.project_memory_permit()?;
        let host = Arc::clone(&self.host);
        let tenant = self.identity.tenant.clone();
        let result = tokio::task::spawn_blocking(move || {
            // A cancelled caller does not free the slot of a running call.
            let _permit = permit;
            let share = host.share_for(tenant.as_ref()).ok_or(HostError::NotFound)?;
            let authority = share.index.project_memory().ok_or(HostError::NotFound)?;
            read(authority)
        })
        .await
        .map_err(|_| HostError::Driver("project memory worker stopped".into()))?;
        self.granted()?;
        result
    }

    /// Runs one change once. The flag tells whether a write was admitted, so
    /// that a later failure cannot claim that nothing changed.
    async fn change_project_memory<P, T>(
        &self,
        method: &'static str,
        params: P,
        confirmation: Option<ProjectConfirmation>,
        run: Run<P, T>,
        after: After<P, T>,
    ) -> Result<(Settled<T>, bool), HostError>
    where
        P: Serialize + Send + 'static,
        T: Send + 'static,
    {
        let digest = request_digest(method, &params)?;
        let permit = self.project_memory_permit()?;
        let confirmed = confirmation
            .is_some_and(|token| self.project_memory.redeem(&token, &digest, Instant::now()));
        let host = Arc::clone(&self.host);
        let identity = self.identity.clone();
        let admission = self.transport_admission.clone();
        let started = Arc::new(AtomicBool::new(false));
        let write_admitted = Arc::clone(&started);
        let outcome = tokio::task::spawn_blocking(move || {
            // A cancelled caller does not free the slot of a running call.
            let _permit = permit;
            let share = host
                .share_for(identity.tenant.as_ref())
                .ok_or(HostError::NotFound)?;
            let authority = share.index.project_memory().ok_or(HostError::NotFound)?;
            let admitted = || {
                // Never consult the transport while holding the decision guard.
                if admission.as_ref().is_some_and(|current| !current()) {
                    return Err(HostError::Busy("listener is draining".into()));
                }
                // The guard is host-wide, so it covers only this check.
                if host.with_current_human(&identity, || ()).is_none() {
                    return Err(if host.is_draining() && !host.is_revoked(&identity) {
                        HostError::Busy("gateway is draining".into())
                    } else {
                        HostError::Revoked
                    });
                }
                write_admitted.store(true, Ordering::Release);
                Ok(())
            };
            let outcome = run(authority, &params, confirmed, &admitted)?;
            if let ProjectMemoryOutcome::Done(result) = &outcome {
                after(&host, share, &params, result);
            }
            Ok::<_, HostError>(outcome)
        })
        .await;
        let started = started.load(Ordering::Acquire);
        // From here on a refusal must not hide a change that may exist.
        if let Err(error) = self.granted() {
            return if started {
                Ok((Settled::Unknown, started))
            } else {
                Err(error)
            };
        }
        let settled = match outcome {
            Ok(Ok(ProjectMemoryOutcome::Done(result))) => Settled::Done(result),
            Ok(Ok(ProjectMemoryOutcome::ConfirmFirst)) if !started => {
                Settled::Confirm(self.project_memory.issue(digest, Instant::now())?)
            }
            Ok(Err(error)) => return Err(error),
            Err(_) if !started => {
                return Err(HostError::Driver("project memory worker stopped".into()));
            }
            Ok(Ok(ProjectMemoryOutcome::ConfirmFirst)) | Err(_) => Settled::Unknown,
        };
        Ok((settled, started))
    }

    // -----------------------------------------------------------------------
    // Gates of the ordinary session methods
    // -----------------------------------------------------------------------

    /// A chat of an isolated project is `NotFound` unless this connection
    /// negotiated the feature and the chat belongs to an active part.
    pub(super) fn check_session_memory(&self, id: &SessionId) -> Result<(), HostError> {
        // Also while sharing is off: the chats are still bound.
        let Some(share) = self.host.profile.as_ref() else {
            return Ok(());
        };
        match session_part(share.index.sessions_root(), id) {
            Ok(None) => Ok(()),
            // An unreadable badge is no badge.
            Ok(Some(_))
                if self.project_memory_granted()
                    && matches!(share.index.session_badge(id), Ok(Some(_))) =>
            {
                Ok(())
            }
            _ => Err(HostError::NotFound),
        }
    }

    pub(super) fn shared_projects(
        &self,
        share: &ProfileShare,
        params: &ProjectsParams,
    ) -> Result<ProjectPage, HostError> {
        if self.project_memory_granted() {
            share.index.projects_with_isolated(params)
        } else {
            share.index.projects(params)
        }
    }

    pub(super) fn shared_page(
        &self,
        share: &ProfileShare,
        params: &PageParams,
    ) -> Result<ProfilePage, HostError> {
        if self.project_memory_granted() {
            share.index.page_with_isolated(params)
        } else {
            share.index.page(params)
        }
    }

    pub(super) fn shared_row(
        &self,
        share: &ProfileShare,
        id: &SessionId,
    ) -> Result<Option<ProfileRow>, HostError> {
        if self.project_memory_granted() {
            share.index.row_with_isolated(id)
        } else {
            share.index.row(id)
        }
    }

    /// The project a new chat starts in. An isolated one is looked up first, so
    /// its key never reaches the lookup that may create a folder.
    pub(super) fn target_project(
        &self,
        share: &ProfileShare,
        project_key: &str,
    ) -> Result<Option<ResolvedProject>, HostError> {
        if self.project_memory_granted()
            && let Some(project) = share.index.resolve_isolated_project(project_key)?
        {
            return Ok(Some(project));
        }
        share.index.resolve_project(project_key)
    }

    /// An existing chat never changes its memory. `target` is `None` when the
    /// chat leaves its project.
    pub(super) fn check_project_move(
        &self,
        share: &ProfileShare,
        id: &SessionId,
        target: Option<&ResolvedProject>,
    ) -> Result<(), HostError> {
        let bound = !self.host.is_ordinary_session(id);
        let isolated = match target {
            Some(project) => share
                .index
                .resolve_isolated_project(&project.project_key)?
                .is_some(),
            None => false,
        };
        if bound || isolated {
            return Err(HostError::Denied(DENIED_MOVE.into()));
        }
        Ok(())
    }

    /// The memory statement for a chat row. Absent = no statement.
    pub(super) fn row_badge(
        &self,
        share: &ProfileShare,
        id: &SessionId,
    ) -> Option<ProjectMemoryBadge> {
        if !self.project_memory_granted() {
            return None;
        }
        share.index.session_badge(id).ok().flatten()
    }
}

/// The wire result of update, relink and delete.
fn finish_change(
    (settled, started): (Settled<ProjectMemoryChange>, bool),
    target: &ProjectMemoryTarget,
    expected: Option<u64>,
) -> Result<ProjectMemoryChange, PortError> {
    let change = match settled {
        Settled::Done(change) => change,
        Settled::Confirm(challenge) => ProjectMemoryChange::ConfirmationRequired { challenge },
        Settled::Unknown => ProjectMemoryChange::Unknown,
    };
    match change.validate_for(target, expected) {
        Ok(()) => Ok(change),
        Err(_) if started => Ok(ProjectMemoryChange::Unknown),
        Err(_) => Err(host_error()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicUsize;

    use harw_protocol::agent_tree::{AgentGraphParams, AgentRunKind};
    use harw_protocol::approvals::ApprovalKind;
    use harw_protocol::project_memory::{
        ProjectFolderDecision, ProjectId, ProjectMemoryChoice, ProjectMemorySettings,
        ProjectMemoryState,
    };
    use harw_protocol::session_wire::{
        AgentsListParams, ApprovalRespondParams, ArchiveParams, AttachParams, AutoTitleSession,
        CreateInParams, CreateParams, Cursor, FileBeginParams, ForkFrom, HelloParams,
        HistoryParams, InterruptParams, MediaGetParams, ProjectSummary, RenameParams,
        SESSION_WIRE_MINOR, SessionMediaModeV1, SessionMediaPreviewV1, SessionMediaSourceV1,
        SetModelParams, SetProjectParams, StreamProfile, SubmitParams,
    };
    use harw_protocol::{
        ApprovalRequest, GatewayPort as _, ImageFormat, MediaRef, SessionPort as _,
    };
    use harw_session_store::{RecordKind, TranscriptRecord};
    use harw_types::{
        ApprovalId, AuthStrength, ContentDigest, DeviceId, ItemId, NodeId, ReviewDecision,
        RiskLevel, TenantId, ThreadRef, TrustZone, TurnId, WorkId,
    };

    use super::*;
    use crate::approvals::{ApprovalBackend as _, MemoryApprovals};
    use crate::driver::{
        CancelSignal, DriverFuture, EventSink, ExecutionAdmission, LiveAgent, SessionLimits,
        Setting, TurnDriver, TurnInput, TurnOutcome,
    };
    use crate::host::{HostConfig, SessionHost, count};
    use crate::identity::test_identity::{scoped, uia};
    use crate::identity::{ClientIdentity, gateway_caps_for_tier};
    use crate::index::{DENIED_READ_ONLY, ProfileIndex, ShareSettings, ThreadOrigin};
    use crate::overview::Overview;
    use crate::replay::MemoryTranscripts;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    const KEY: &str = "garden-0123456789ab";

    /// No test here runs a turn.
    #[derive(Default)]
    struct QuietDriver {
        /// Child agents run.
        running: AtomicBool,
        forgotten: AtomicUsize,
        live: Mutex<Vec<LiveAgent>>,
    }

    impl TurnDriver for QuietDriver {
        fn live_agents(&self) -> Vec<LiveAgent> {
            self.live
                .lock()
                .map(|live| live.clone())
                .unwrap_or_default()
        }

        fn supports_agent_selection(&self) -> bool {
            true
        }

        fn has_running_agents(&self, _: &SessionId) -> bool {
            self.running.load(Ordering::SeqCst)
        }

        fn forget_session(&self, _: &SessionId) -> Result<(), HostError> {
            self.forgotten.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn prepare_execution(&self, _: &SessionId, _: ExecutionAdmission) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn run_turn(
            &self,
            _: TurnInput,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            Box::pin(async { Ok(TurnOutcome::Completed) })
        }

        fn resume_after_approval(
            &self,
            _: &SessionId,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            Box::pin(async { Ok(TurnOutcome::Completed) })
        }

        fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn model_name(&self, _: &SessionId) -> Option<String> {
            None
        }
    }

    /// Requires a confirmation for every change and counts the admitted writes.
    #[derive(Default)]
    struct Scripted {
        root: PathBuf,
        writes: AtomicUsize,
        /// Answers with the revision of the request, which no change may do.
        stale: AtomicBool,
        /// Knows no projects with their own memory at all.
        plain: AtomicBool,
        /// The project is not usable, so its chats have no badge.
        locked: AtomicBool,
        /// Calls of the lookup that may create a folder.
        resolved: AtomicUsize,
        /// Chats of the isolated project.
        rows: Mutex<Vec<ProfileRow>>,
        /// Chats that read from the isolated project.
        readers: Mutex<HashSet<SessionId>>,
        /// Nobody can tell who read from it.
        unreadable: AtomicBool,
        /// Chats whose released reads were removed.
        forgotten: Mutex<Vec<SessionId>>,
        /// Released reads cannot be removed.
        stuck: AtomicBool,
    }

    fn part() -> TestResult<harw_session_store::PartId> {
        Ok(harw_session_store::PartId::parse(&"2".repeat(64))?)
    }

    fn badge() -> ProjectMemoryBadge {
        ProjectMemoryBadge {
            state: ProjectMemoryState::Isolated,
            project_id: None,
            part_id: None,
            settings: None,
            learned_in: None,
        }
    }

    fn view(revision: u64) -> Result<ProjectMemoryView, HostError> {
        let invalid = |_| HostError::Protocol("fixture".into());
        Ok(ProjectMemoryView {
            project_key: KEY.into(),
            label: "Garden".into(),
            instance_id: None,
            project_id: Some(ProjectId::parse(&"1".repeat(32)).map_err(invalid)?),
            part_id: Some(PartId::parse(&"2".repeat(64)).map_err(invalid)?),
            revision,
            state: ProjectMemoryState::Isolated,
            settings: Some(ProjectMemorySettings {
                read_general: true,
                include_unknown_origin: false,
                read_projects: false,
                released: false,
            }),
            selected: Vec::new(),
            unknown_origin_entries: None,
        })
    }

    impl Scripted {
        fn change<P>(
            &self,
            _: &P,
            confirmed: bool,
            admitted: Admitted<'_>,
        ) -> Result<ProjectMemoryOutcome<ProjectMemoryChange>, HostError> {
            if !confirmed {
                return Ok(ProjectMemoryOutcome::ConfirmFirst);
            }
            admitted()?;
            self.writes.fetch_add(1, Ordering::SeqCst);
            let revision = if self.stale.load(Ordering::SeqCst) {
                1
            } else {
                2
            };
            Ok(ProjectMemoryOutcome::Done(ProjectMemoryChange::Applied {
                memory: Box::new(view(revision)?),
            }))
        }
    }

    impl ProjectMemoryAuthority for Scripted {
        fn create(
            &self,
            _: &ProjectCreateParams,
            confirmed: bool,
            admitted: Admitted<'_>,
        ) -> Result<ProjectMemoryOutcome<ProjectCreateResult>, HostError> {
            if !confirmed {
                return Ok(ProjectMemoryOutcome::ConfirmFirst);
            }
            admitted()?;
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(ProjectMemoryOutcome::Done(ProjectCreateResult::Created {
                memory: Box::new(view(1)?),
                session_id: None,
            }))
        }
        fn view(&self, _: &ProjectMemoryTarget) -> Result<ProjectMemoryView, HostError> {
            view(1)
        }
        fn sources(
            &self,
            _: &ProjectMemoryTarget,
        ) -> Result<ProjectMemorySourcesResult, HostError> {
            Ok(ProjectMemorySourcesResult {
                sources: Vec::new(),
            })
        }
        fn update(
            &self,
            params: &ProjectMemoryUpdateParams,
            confirmed: bool,
            admitted: Admitted<'_>,
        ) -> Result<ProjectMemoryOutcome<ProjectMemoryChange>, HostError> {
            self.change(params, confirmed, admitted)
        }
        fn relink(
            &self,
            params: &ProjectMemoryRelinkParams,
            confirmed: bool,
            admitted: Admitted<'_>,
        ) -> Result<ProjectMemoryOutcome<ProjectMemoryChange>, HostError> {
            self.change(params, confirmed, admitted)
        }
        fn delete(
            &self,
            params: &ProjectMemoryDeleteParams,
            confirmed: bool,
            admitted: Admitted<'_>,
        ) -> Result<ProjectMemoryOutcome<ProjectMemoryChange>, HostError> {
            self.change(params, confirmed, admitted)
        }
        fn reads_released(&self, id: &SessionId, _: &ProjectMemoryView) -> bool {
            self.unreadable.load(Ordering::SeqCst)
                || self
                    .readers
                    .lock()
                    .map_or(true, |readers| readers.contains(id))
        }
        fn forget_released_reads(&self, id: &SessionId) -> Result<(), HostError> {
            if self.stuck.load(Ordering::SeqCst) {
                return Err(HostError::Storage("stuck".into()));
            }
            self.forgotten
                .lock()
                .map_err(|_| HostError::Storage("poisoned".into()))?
                .push(id.clone());
            Ok(())
        }
    }

    impl ProfileIndex for Scripted {
        fn sessions_root(&self) -> &Path {
            &self.root
        }
        fn projects(&self, _: &ProjectsParams) -> Result<ProjectPage, HostError> {
            Ok(ProjectPage {
                projects: Vec::new(),
                next_cursor: None,
            })
        }
        fn page(&self, _: &PageParams) -> Result<ProfilePage, HostError> {
            Ok(ProfilePage {
                rows: Vec::new(),
                next_cursor: None,
            })
        }
        fn row(&self, _: &SessionId) -> Result<Option<ProfileRow>, HostError> {
            Ok(None)
        }
        fn newest(&self, _: usize) -> Result<Vec<ProfileRow>, HostError> {
            Ok(Vec::new())
        }
        fn resolve_project(&self, _: &str) -> Result<Option<ResolvedProject>, HostError> {
            self.resolved.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }
        fn workdir(&self, _: &SessionId) -> Result<Option<PathBuf>, HostError> {
            Ok(None)
        }
        fn project_memory(&self) -> Option<&dyn ProjectMemoryAuthority> {
            (!self.plain.load(Ordering::SeqCst)).then_some(self as &dyn ProjectMemoryAuthority)
        }
        fn projects_with_isolated(&self, _: &ProjectsParams) -> Result<ProjectPage, HostError> {
            Ok(ProjectPage {
                projects: vec![ProjectSummary {
                    project_key: KEY.into(),
                    label: "Garden".into(),
                    path_hint: None,
                    session_count: 1,
                    last_activity: jiff::Timestamp::now(),
                    active_count: 0,
                    memory: Some(badge()),
                }],
                next_cursor: None,
            })
        }
        fn page_with_isolated(&self, _: &PageParams) -> Result<ProfilePage, HostError> {
            let rows = self
                .rows
                .lock()
                .map_err(|_| HostError::Storage("poisoned".into()))?;
            Ok(ProfilePage {
                rows: rows.clone(),
                next_cursor: None,
            })
        }
        fn row_with_isolated(&self, id: &SessionId) -> Result<Option<ProfileRow>, HostError> {
            let rows = self
                .rows
                .lock()
                .map_err(|_| HostError::Storage("poisoned".into()))?;
            Ok(rows.iter().find(|row| row.session_id == *id).cloned())
        }
        fn bind_new_session(
            &self,
            id: &SessionId,
            project: &ResolvedProject,
        ) -> Result<(), HostError> {
            if project.project_key != KEY {
                return Ok(());
            }
            // Refused by the store as soon as anything exists under `id`.
            let part = part().map_err(|error| HostError::Storage(error.to_string()))?;
            Ok(harw_session_store::bind_session(&self.root, id, &part)?)
        }
        fn bind_fork(&self, source: &SessionId, new: &SessionId) -> Result<(), HostError> {
            match session_part(&self.root, source)? {
                None => Ok(()),
                Some(part) => Ok(harw_session_store::bind_session(&self.root, new, &part)?),
            }
        }
        fn resolve_isolated_project(
            &self,
            project_key: &str,
        ) -> Result<Option<ResolvedProject>, HostError> {
            Ok((project_key == KEY).then(|| ResolvedProject {
                project_key: KEY.into(),
                project_root: self.root.clone(),
                label: "Garden".into(),
            }))
        }
        fn session_badge(&self, _: &SessionId) -> Result<Option<ProjectMemoryBadge>, HostError> {
            if self.locked.load(Ordering::SeqCst) {
                return Ok(None);
            }
            Ok(Some(badge()))
        }
    }

    struct Fixture {
        state: tempfile::TempDir,
        _profile: tempfile::TempDir,
        host: SessionHost,
        driver: Arc<QuietDriver>,
        index: Arc<Scripted>,
        approvals: Arc<MemoryApprovals>,
        tenant: TenantId,
    }

    fn share(mode: ShareMode, tenant: &TenantId, index: &Arc<Scripted>) -> ProfileShare {
        ProfileShare {
            settings: ShareSettings {
                mode,
                tenant: tenant.clone(),
                legacy_rows: 10,
                listener_tier: PermissionTier::Owner,
            },
            index: Arc::clone(index) as Arc<dyn ProfileIndex>,
        }
    }

    fn fixture(mode: ShareMode) -> TestResult<Fixture> {
        let state = tempfile::tempdir()?;
        let profile = tempfile::tempdir()?;
        let tenant = TenantId::try_from_str("tenant-a")?;
        let index = Arc::new(Scripted {
            root: profile.path().to_path_buf(),
            ..Scripted::default()
        });
        let driver = Arc::new(QuietDriver::default());
        let approvals = Arc::new(MemoryApprovals::new());
        let host = SessionHost::open_with_profile(
            HostConfig::new(state.path().to_path_buf()),
            Arc::clone(&driver) as Arc<dyn TurnDriver>,
            Arc::new(MemoryTranscripts::new()),
            Arc::clone(&approvals) as Arc<dyn crate::approvals::ApprovalBackend>,
            crate::tool_host::ToolHost::disabled(),
            share(mode, &tenant, &index),
        )?;
        Ok(Fixture {
            state,
            _profile: profile,
            host,
            driver,
            index,
            approvals,
            tenant,
        })
    }

    impl Fixture {
        fn owner(&self) -> ClientIdentity {
            let mut identity = scoped(1, PermissionTier::Owner, &self.tenant);
            identity.caps = identity
                .caps
                .with(gateway_caps_for_tier(PermissionTier::Owner));
            identity
        }

        async fn connect(&self, identity: ClientIdentity) -> TestResult<HostConnection> {
            let connection = self.host.connect(identity)?;
            connection
                .hello(HelloParams {
                    client_label: "project memory test".into(),
                    wire_minor: SESSION_WIRE_MINOR,
                    features: Vec::new(),
                    requested_caps: None,
                })
                .await?;
            Ok(connection)
        }

        /// Whether a hello that asks for the feature gets it.
        async fn offered(&self, identity: ClientIdentity, wire_minor: u32) -> TestResult<bool> {
            let connection = self.host.connect(identity)?;
            let ack = connection
                .hello(HelloParams {
                    client_label: "project memory test".into(),
                    wire_minor,
                    features: vec![features::PROJECT_MEMORY_V1.into()],
                    requested_caps: None,
                })
                .await?;
            let offered = ack
                .features
                .iter()
                .any(|name| name == features::PROJECT_MEMORY_V1);
            assert_eq!(connection.project_memory_granted(), offered);
            Ok(offered)
        }

        /// The features that a hello on an ordinary connection gets of `names`.
        async fn announced(
            &self,
            identity: ClientIdentity,
            names: &[&str],
        ) -> TestResult<Vec<String>> {
            let connection = self.host.connect(identity)?;
            let ack = connection
                .hello(HelloParams {
                    client_label: "project memory test".into(),
                    wire_minor: SESSION_WIRE_MINOR,
                    features: names.iter().map(|name| (*name).to_owned()).collect(),
                    requested_caps: None,
                })
                .await?;
            // The announcement alone shows nothing here.
            assert_eq!(
                connection.project_memory_granted(),
                ack.features
                    .iter()
                    .any(|name| name == features::PROJECT_MEMORY_V1)
            );
            Ok(ack.features)
        }

        /// A visit after its hello, and the features it got of `names`.
        async fn visit(
            &self,
            channel: ClientChannel,
            identity: ClientIdentity,
            names: &[&str],
        ) -> TestResult<(HostConnection, Vec<String>)> {
            let mut visit =
                self.host
                    .connect_client_domain(identity, channel, Arc::new(|write| write()))?;
            visit.bind_transport_admission(Arc::new(|| true));
            visit.bind_client_domain_carrier(Arc::new(|write| write()));
            let ack = visit
                .hello(HelloParams {
                    client_label: "project memory test".into(),
                    wire_minor: SESSION_WIRE_MINOR,
                    features: names.iter().map(|name| (*name).to_owned()).collect(),
                    requested_caps: Some(channel.domain_caps()),
                })
                .await?;
            Ok((visit, ack.features))
        }

        /// A hosted chat that `owner` started in the isolated project.
        async fn bound_chat(&self, owner: &HostConnection) -> TestResult<SessionId> {
            let id = owner
                .create_in(CreateInParams {
                    project_key: KEY.into(),
                    title: None,
                })
                .await?
                .session_id;
            self.index
                .rows
                .lock()
                .map_err(|_| "poisoned")?
                .push(ProfileRow {
                    session_id: id.clone(),
                    title: "Beds".into(),
                    stored_title: None,
                    project_key: Some(KEY.into()),
                    project_label: Some("Garden".into()),
                    updated_at: jiff::Timestamp::now(),
                    turns: 1,
                    first_message: None,
                    origin: ThreadOrigin::Gateway,
                    last_origin: None,
                    archived: false,
                });
            Ok(id)
        }

        /// An owner connection after a hello that granted the feature.
        async fn granted(&self) -> TestResult<HostConnection> {
            let connection = self.connect(self.owner()).await?;
            let caps = connection.granted()?;
            assert!(connection.project_memory_available(caps, PROJECT_MEMORY_WIRE_MINOR));
            connection.set_project_memory(true);
            Ok(connection)
        }

        fn writes(&self) -> usize {
            self.index.writes.load(Ordering::SeqCst)
        }

        /// The chats whose released reads were removed.
        fn forgotten(&self) -> TestResult<Vec<SessionId>> {
            let forgotten = self.index.forgotten.lock().map_err(|_| "poisoned")?;
            Ok(forgotten.clone())
        }
    }

    /// The same person on an enrolled phone, as a visit over Onion sees them.
    fn on_phone(identity: ClientIdentity) -> TestResult<ClientIdentity> {
        Ok(ClientIdentity {
            zone: TrustZone::Remote,
            strength: AuthStrength::MutualTls,
            device: Some(DeviceId::try_from_str("phone")?),
            authenticated_node: Some(NodeId::try_from_str("phone-node")?),
            authenticated_key_fingerprint: Some([11; 32]),
            ..identity
        })
    }

    fn update(read_general: bool) -> TestResult<ProjectMemoryUpdateParams> {
        Ok(ProjectMemoryUpdateParams {
            target: ProjectMemoryTarget {
                project_key: KEY.into(),
                instance_id: None,
            },
            project_id: Some(ProjectId::parse(&"1".repeat(32))?),
            expected_revision: 1,
            read_general: Some(read_general),
            include_unknown_origin: None,
            read_projects: None,
            released: None,
            sources: None,
            confirmation: None,
        })
    }

    async fn challenge(
        connection: &HostConnection,
        params: ProjectMemoryUpdateParams,
    ) -> TestResult<ProjectConfirmation> {
        match connection.run_project_memory_update(params).await? {
            ProjectMemoryChange::ConfirmationRequired { challenge } => Ok(challenge.confirmation),
            _ => Err("expected a confirmation request".into()),
        }
    }

    #[test]
    fn a_challenge_is_bound_single_use_bounded_and_expires() -> TestResult {
        let visit = Visit::default();
        let now = Instant::now();
        let (one, other) = ([1_u8; 32], [2_u8; 32]);

        let token = visit.issue(one, now)?.confirmation;
        assert!(!visit.redeem(&token, &other, now), "another request");
        assert!(!visit.redeem(&token, &one, now), "already spent");

        let token = visit.issue(one, now)?.confirmation;
        assert!(visit.redeem(&token, &one, now));
        assert!(!visit.redeem(&token, &one, now));

        let token = visit.issue(one, now)?.confirmation;
        assert!(!visit.redeem(&token, &one, now + CHALLENGE_LIFETIME));

        let oldest = visit.issue(one, now)?.confirmation;
        for _ in 0..MAX_CHALLENGES {
            visit.issue(one, now)?;
        }
        assert!(!visit.redeem(&oldest, &one, now));
        let open = visit.challenges.lock().map_err(|_| "poisoned")?.len();
        assert_eq!(open, MAX_CHALLENGES);
        Ok(())
    }

    #[test]
    fn a_confirmation_covers_the_method_and_every_field() -> TestResult {
        let digest = request_digest(METHOD_PROJECT_MEMORY_UPDATE, &update(true)?)?;
        assert_eq!(
            digest,
            request_digest(METHOD_PROJECT_MEMORY_UPDATE, &update(true)?)?
        );
        assert_ne!(
            digest,
            request_digest(METHOD_PROJECT_MEMORY_UPDATE, &update(false)?)?
        );
        assert_ne!(
            digest,
            request_digest(METHOD_PROJECT_MEMORY_DELETE, &update(true)?)?
        );
        Ok(())
    }

    #[tokio::test]
    async fn only_an_owner_with_observe_and_steer_on_a_shared_profile_may_ask() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let owner = fx.connect(fx.owner()).await?;
        let caps = owner.granted()?;
        let minor = PROJECT_MEMORY_WIRE_MINOR;
        assert!(owner.project_memory_available(caps, minor));
        assert!(!owner.project_memory_available(caps, minor - 1));
        assert!(!owner.project_memory_available(ClientCaps::OBSERVE, minor));
        // Available is not granted.
        assert!(matches!(
            owner.run_project_memory_update(update(true)?).await,
            Err(PortError::Denied(_))
        ));

        let maintainer = scoped(2, PermissionTier::Maintainer, &fx.tenant);
        let maintainer = fx.connect(maintainer).await?;
        maintainer.set_project_memory(true);
        assert!(!maintainer.project_memory_available(ClientCaps::ALL, minor));
        assert!(matches!(
            maintainer.run_project_memory_update(update(true)?).await,
            Err(PortError::Denied(_))
        ));

        let mut agent = fx.owner();
        agent.agent = uia(3, &[]).agent;
        let mut agent_connection = fx.connect(fx.owner()).await?;
        agent_connection.identity = agent;
        assert!(!agent_connection.project_memory_available(ClientCaps::ALL, minor));

        let read_only = fixture(ShareMode::Read)?;
        let connection = read_only.connect(read_only.owner()).await?;
        assert!(!connection.project_memory_available(ClientCaps::ALL, minor));
        assert_eq!(fx.writes() + read_only.writes(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_change_runs_once_after_its_own_confirmation() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let connection = fx.granted().await?;
        let token = challenge(&connection, update(true)?).await?;
        assert_eq!(fx.writes(), 0);

        // The token of one request does not confirm another one.
        let mut other = update(false)?;
        other.confirmation = Some(token);
        challenge(&connection, other).await?;
        assert_eq!(fx.writes(), 0);

        let mut confirmed = update(true)?;
        confirmed.confirmation = Some(challenge(&connection, update(true)?).await?);
        let change = connection
            .run_project_memory_update(confirmed.clone())
            .await?;
        assert!(matches!(change, ProjectMemoryChange::Applied { .. }));
        assert_eq!(fx.writes(), 1);
        challenge(&connection, confirmed.clone()).await?;

        // Another connection, or a new hello without the feature, starts over.
        let token = challenge(&connection, update(true)?).await?;
        confirmed.confirmation = Some(token);
        challenge(&fx.granted().await?, confirmed.clone()).await?;
        connection.set_project_memory(false);
        connection.set_project_memory(true);
        challenge(&connection, confirmed).await?;
        assert_eq!(fx.writes(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn an_impossible_answer_after_a_write_is_uncertain() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let connection = fx.granted().await?;
        fx.index.stale.store(true, Ordering::SeqCst);
        let mut params = update(true)?;
        params.confirmation = Some(challenge(&connection, update(true)?).await?);
        let change = connection.run_project_memory_update(params).await?;
        assert!(matches!(change, ProjectMemoryChange::Unknown));

        // The scripted project reads general memory, which was not asked for.
        let mut create = ProjectCreateParams {
            request_id: "r-1".into(),
            name: "Garden".into(),
            memory: ProjectMemoryChoice::Isolated,
            read_general: false,
            read_projects: false,
            released: false,
            instance_id: None,
            confirmation: None,
        };
        let ProjectCreateResult::ConfirmationRequired { challenge } =
            connection.run_project_create(create.clone()).await?
        else {
            return Err("expected a confirmation request".into());
        };
        create.confirmation = Some(challenge.confirmation);
        let result = connection.run_project_create(create).await?;
        assert!(matches!(result, ProjectCreateResult::Unknown));
        Ok(())
    }

    #[tokio::test]
    async fn chats_of_an_isolated_project_stay_hidden_and_never_move() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let (ordinary, bound) = (SessionId::new(), SessionId::new());
        let part = harw_session_store::PartId::parse(&"2".repeat(64))?;
        harw_session_store::bind_session(&fx.index.root, &bound, &part)?;
        let share = fx.host.inner.profile.as_ref().ok_or("missing share")?;

        let hidden = fx.connect(fx.owner()).await?;
        hidden.check_session_memory(&ordinary)?;
        assert_eq!(
            hidden.check_session_memory(&bound),
            Err(HostError::NotFound)
        );
        assert!(hidden.target_project(share, KEY)?.is_none());
        assert!(hidden.row_badge(share, &bound).is_none());

        let visible = fx.granted().await?;
        visible.check_session_memory(&bound)?;
        let project = visible
            .target_project(share, KEY)?
            .ok_or("missing isolated project")?;
        assert!(visible.row_badge(share, &bound).is_some());
        for (id, target) in [(&bound, None), (&ordinary, Some(&project))] {
            assert!(matches!(
                visible.check_project_move(share, id, target),
                Err(HostError::Denied(_))
            ));
        }
        visible.check_project_move(share, &ordinary, None)?;
        Ok(())
    }

    fn not_found<T>(call: &str, answer: Result<T, PortError>) {
        assert!(matches!(answer, Err(PortError::NotFound)), "{call}");
    }

    fn attach_to(id: &SessionId) -> AttachParams {
        AttachParams {
            session_id: id.clone(),
            from: None,
            profile: StreamProfile::default(),
            tail_items: 10,
        }
    }

    fn history_of(id: &SessionId) -> HistoryParams {
        HistoryParams {
            session_id: id.clone(),
            before: Cursor::start(0),
            limit: 10,
        }
    }

    fn prompt_to(id: &SessionId) -> SubmitParams {
        SubmitParams {
            session_id: id.clone(),
            text: "hello".into(),
            expect_head: Cursor::start(0),
            client_msg_id: "msg-1".into(),
            force: true,
            images: Vec::new(),
            files: Vec::new(),
            rewind_before: None,
        }
    }

    fn file_for(id: &SessionId) -> FileBeginParams {
        FileBeginParams {
            session_id: id.clone(),
            name: "notes.txt".into(),
            mime: "text/plain".into(),
            size_bytes: 1,
            sha256: "a".repeat(64),
        }
    }

    fn move_to(id: &SessionId, project_key: &str) -> SetProjectParams {
        SetProjectParams {
            session_id: id.clone(),
            project_key: project_key.into(),
        }
    }

    fn fork_of(source: &SessionId) -> CreateParams {
        CreateParams {
            fork_from: Some(ForkFrom {
                session_id: source.clone(),
                before_item: "item-1".into(),
                displayed: None,
            }),
            ..CreateParams::default()
        }
    }

    fn approval() -> ApprovalRequest {
        let now = jiff::Timestamp::now();
        ApprovalRequest {
            id: ApprovalId::new(),
            work_id: WorkId::new(),
            kind: ApprovalKind::Exec {
                turn_id: TurnId::new(),
                command: vec!["true".into()],
                cwd: "/".into(),
                reasoning: None,
            },
            summary: "run true".into(),
            risk: RiskLevel::Low,
            requested_at: now,
            timeout_at: ApprovalRequest::default_timeout_at(now),
            decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
        }
    }

    #[tokio::test]
    async fn hello_grants_the_feature_only_where_it_is_available() -> TestResult {
        let minor = PROJECT_MEMORY_WIRE_MINOR;
        let fx = fixture(ShareMode::Continue)?;
        assert!(fx.offered(fx.owner(), minor).await?);
        assert!(!fx.offered(fx.owner(), minor - 1).await?);
        let maintainer = scoped(2, PermissionTier::Maintainer, &fx.tenant);
        assert!(!fx.offered(maintainer, minor).await?);
        // Not asked for is not granted.
        let silent = fx.connect(fx.owner()).await?;
        assert!(!silent.project_memory_granted());

        fx.index.plain.store(true, Ordering::SeqCst);
        assert!(!fx.offered(fx.owner(), minor).await?);
        let read_only = fixture(ShareMode::Read)?;
        assert!(!read_only.offered(read_only.owner(), minor).await?);
        Ok(())
    }

    #[tokio::test]
    async fn without_the_feature_a_bound_chat_does_not_exist() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let visible = fx.granted().await?;
        let id = fx.bound_chat(&visible).await?;
        let request = approval();
        fx.approvals.issue(&id, request.clone())?;
        let hidden = fx.connect(fx.owner()).await?;
        hidden.session_files.store(true, Ordering::Release);
        hidden.media_preview.set_negotiated(true);
        hidden.auto_title.store(true, Ordering::SeqCst);
        hidden
            .existing_project_assignment
            .store(true, Ordering::SeqCst);

        not_found("attach", hidden.attach(attach_to(&id)).await);
        not_found("history", hidden.history(history_of(&id)).await);
        not_found("submit", hidden.submit(prompt_to(&id)).await);
        not_found(
            "interrupt",
            hidden
                .interrupt(InterruptParams {
                    session_id: id.clone(),
                    turn_id: None,
                })
                .await,
        );
        not_found("resume", hidden.resume(id.clone()).await);
        not_found("close", hidden.close(id.clone()).await);
        not_found("detach", hidden.detach(id.clone()).await);
        not_found(
            "set_model",
            hidden
                .set_model(SetModelParams {
                    session_id: id.clone(),
                    model: "other".into(),
                })
                .await,
        );
        not_found(
            "rename",
            hidden
                .rename(RenameParams {
                    session_id: id.clone(),
                    title: "other".into(),
                })
                .await,
        );
        not_found(
            "archive",
            hidden
                .archive(ArchiveParams {
                    session_id: id.clone(),
                    archived: true,
                })
                .await,
        );
        not_found("set_project", hidden.set_project(move_to(&id, "")).await);
        not_found(
            "set_existing_project",
            hidden.set_existing_project(move_to(&id, "other")).await,
        );
        not_found("adopt", hidden.adopt(id.clone()).await);
        not_found("fork", hidden.create(fork_of(&id)).await);
        not_found("file_begin", hidden.file_begin(file_for(&id)).await);
        not_found(
            "media preview",
            hidden
                .session_media_preview(SessionMediaPreviewV1 {
                    session_id: id.clone(),
                    source: SessionMediaSourceV1::Canonical {
                        item_id: ItemId::new(),
                    },
                    attachment_index: 0,
                    mode: SessionMediaModeV1::Thumbnail,
                    continuation: None,
                })
                .await,
        );
        not_found(
            "media_get",
            hidden
                .media_get(MediaGetParams {
                    session_id: id.clone(),
                    media: MediaRef::new(ContentDigest::of(b"image"), ImageFormat::Png, 5, 1, 1)?,
                })
                .await,
        );
        not_found(
            "respond",
            hidden
                .respond(ApprovalRespondParams {
                    request_id: request.id.clone(),
                    decision: ReviewDecision::Approved,
                    reason: None,
                })
                .await,
        );
        assert_eq!(fx.approvals.pending(&id)?.len(), 1);
        assert!(matches!(
            hidden.tool_admission(&id, None),
            Err(HostError::NotFound)
        ));
        let title = AutoTitleSession {
            session_id: id.clone(),
            expected_generation: 0,
        };
        assert!(matches!(
            hidden.auto_title_slot(&title),
            Err(HostError::NotFound)
        ));
        assert!(!hidden.auto_title_probe(title).await?);

        // None of the refused calls changed the chat.
        assert_eq!(fx.index.resolved.load(Ordering::SeqCst), 0);
        let state = fx.host.inner.slot(&id)?;
        assert_eq!(state.lock()?.record.state, HostedState::Idle);
        assert!(state.lock()?.attachments.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_hidden_chat_answers_like_an_unknown_one_in_read_mode() -> TestResult {
        let fx = fixture(ShareMode::Read)?;
        let owner = fx.connect(fx.owner()).await?;
        owner.session_files.store(true, Ordering::Release);
        let hidden = owner.create(CreateParams::default()).await?.session_id;
        harw_session_store::bind_session(&fx.index.root, &hidden, &part()?)?;

        for id in [hidden, SessionId::new()] {
            for refusal in [
                owner.submit(prompt_to(&id)).await.err(),
                owner.file_begin(file_for(&id)).await.err(),
            ] {
                assert_eq!(refusal, Some(PortError::Denied(DENIED_READ_ONLY.into())));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn lists_and_counters_show_a_bound_chat_only_with_the_feature() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        fx.host
            .install_overview(Arc::new(Overview::new(None, None)))?;
        let visible = fx.granted().await?;
        let id = fx.bound_chat(&visible).await?;
        let hidden = fx.connect(fx.owner()).await?;
        for connection in [&visible, &hidden] {
            connection.overview.store(true, Ordering::SeqCst);
            connection.agent_select.store(true, Ordering::Release);
        }
        fx.driver
            .live
            .lock()
            .map_err(|_| "poisoned")?
            .push(LiveAgent {
                agent_id: "agent-1".into(),
                session_id: id.clone(),
                parent: None,
                role: "worker".into(),
                model: None,
                state: "running".into(),
                current_tool: None,
                started_ms: 0,
                tool_calls: 0,
                tokens: None,
            });
        {
            let slot = fx.host.inner.slot(&id)?;
            let mut state = slot.lock()?;
            state.record.agent = Some("coder".into());
            fx.host.inner.records.save(&state.record)?;
            assert!(state.arbiter.begin_maintenance());
        }

        let (_, _frames) = visible.attach(attach_to(&id)).await?;

        for (connection, expected) in [(&visible, 1), (&hidden, 0)] {
            assert_eq!(count(connection.list().await?.len()), expected);
            assert_eq!(count(connection.sessions().await?.len()), expected);
            let page = connection.page(PageParams::default()).await?;
            assert_eq!(count(page.sessions.len()), expected);
            let agents = connection.agents_list(AgentsListParams::default()).await?;
            assert_eq!(count(agents.running.len()), expected);
            assert_eq!(count(agents.selected.len()), expected);
            let status = connection.status().await?;
            assert_eq!(status.sessions, expected);
            assert_eq!(status.running_turns, expected);
            let attached: u32 = connection
                .connections()
                .await?
                .connections
                .iter()
                .map(|entry| entry.attached)
                .sum();
            assert_eq!(attached, expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_agent_graph_of_a_bound_chat_needs_the_feature() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        // Without an overview no hello grants the graph.
        fx.host
            .install_overview(Arc::new(Overview::new(None, None)))?;
        let visible = fx.host.connect(fx.owner())?;
        let hidden = fx.host.connect(fx.owner())?;
        // Both know the graph; only one knows projects with their own memory.
        let all = [
            features::OVERVIEW,
            features::AGENT_GRAPH_V1,
            features::PROJECT_MEMORY_V1,
        ];
        for (connection, names) in [(&visible, &all[..]), (&hidden, &all[..2])] {
            let ack = connection
                .hello(HelloParams {
                    client_label: "project memory test".into(),
                    wire_minor: SESSION_WIRE_MINOR,
                    features: names.iter().map(|name| (*name).to_owned()).collect(),
                    requested_caps: None,
                })
                .await?;
            for name in names {
                assert!(ack.features.iter().any(|granted| granted == name), "{name}");
            }
        }
        assert!(visible.project_memory_granted());
        assert!(!hidden.project_memory_granted());

        let id = fx.bound_chat(&visible).await?;
        fx.driver
            .live
            .lock()
            .map_err(|_| "poisoned")?
            .push(LiveAgent {
                agent_id: "agent-1".into(),
                session_id: id.clone(),
                parent: Some(id.as_str().to_owned()),
                role: "worker".into(),
                model: None,
                state: "running".into(),
                current_tool: None,
                started_ms: 0,
                tool_calls: 0,
                tokens: None,
            });
        let asked = |session_id: &SessionId, after: Option<String>| AgentGraphParams {
            session_id: session_id.clone(),
            after,
        };

        let graph = visible.agent_graph(asked(&id, None)).await?;
        graph.validate(&asked(&id, None))?;
        let tree = graph.tree.as_ref().ok_or("missing tree")?;
        let [root, child] = tree.nodes.as_slice() else {
            return Err("expected the chat and its agent".into());
        };
        assert_eq!(root.id, id.as_str());
        assert_eq!((child.id.as_str(), child.depth), ("agent-1", 1));
        assert_eq!(child.kind, AgentRunKind::Unknown);
        // Unknown, which is not the same as no jobs.
        assert!(graph.jobs.is_none());
        assert!(!graph.jobs_truncated);

        // Not even a known revision tells the chat from one that never existed.
        let missing = SessionId::new();
        for after in [None, Some(graph.revision.clone())] {
            for session_id in [&id, &missing] {
                let answer = hidden.agent_graph(asked(session_id, after.clone())).await;
                not_found("agent_graph", answer);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn with_the_feature_a_bound_chat_is_an_ordinary_one_with_a_badge() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let owner = fx.granted().await?;
        let id = fx.bound_chat(&owner).await?;

        let (_, _frames) = owner.attach(attach_to(&id)).await?;
        owner.history(history_of(&id)).await?;
        let row = owner
            .rename(RenameParams {
                session_id: id.clone(),
                title: "Beds in spring".into(),
            })
            .await?;
        assert!(row.memory.is_some());
        assert_eq!(row.project_key.as_deref(), Some(KEY));
        let page = owner.page(PageParams::default()).await?;
        let [row] = page.sessions.as_slice() else {
            return Err("expected exactly the bound chat".into());
        };
        assert_eq!(row.session_id, id);
        assert!(row.memory.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn an_open_stream_can_be_closed_after_its_project_was_locked() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let owner = fx.granted().await?;
        let id = fx.bound_chat(&owner).await?;
        let (_, _frames) = owner.attach(attach_to(&id)).await?;

        fx.index.locked.store(true, Ordering::SeqCst);
        not_found("history", owner.history(history_of(&id)).await);
        owner.detach(id.clone()).await?;
        not_found("second detach", owner.detach(id).await);
        Ok(())
    }

    #[tokio::test]
    async fn a_new_chat_is_bound_before_anything_exists_under_its_id() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let hidden = fx.connect(fx.owner()).await?;
        let refused = hidden
            .create_in(CreateInParams {
                project_key: KEY.into(),
                title: None,
            })
            .await;
        assert!(matches!(refused, Err(PortError::Denied(_))));

        // The store refuses to bind an id that already has metadata.
        let owner = fx.granted().await?;
        let id = fx.bound_chat(&owner).await?;
        let root = &fx.index.root;
        assert_eq!(session_part(root, &id)?, Some(part()?));
        let own = harw_session_store::part_sessions_root(root, &part()?)?.ok_or("missing part")?;
        let sidecar = meta::meta_path(root, &id);
        assert!(sidecar.starts_with(&own) && sidecar.exists());
        let saved = meta::load(root, &id)?.ok_or("missing metadata")?;
        assert_eq!(saved.project_key.as_deref(), Some(KEY));
        Ok(())
    }

    #[tokio::test]
    async fn a_fork_stays_in_the_part_of_its_source() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let owner = fx.granted().await?;
        let bound = fx.bound_chat(&owner).await?;
        let ordinary = owner.create(CreateParams::default()).await?.session_id;
        let root = &fx.index.root;

        // The driver copies no history, so both forks end after the binding.
        for (source, expected) in [(&bound, Some(part()?)), (&ordinary, None)] {
            let new = SessionId::new();
            let fork = owner.create_prepared(fork_of(source), new.clone(), None);
            assert!(fork.await.is_err());
            assert_eq!(session_part(root, &new)?, expected);
        }

        let hidden = fx.connect(fx.owner()).await?;
        let new = SessionId::new();
        let fork = hidden.create_prepared(fork_of(&bound), new.clone(), None);
        assert!(matches!(fork.await, Err(HostError::NotFound)));
        assert_eq!(session_part(root, &new)?, None);
        Ok(())
    }

    #[tokio::test]
    async fn no_chat_moves_into_or_out_of_an_isolated_project() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let owner = fx.granted().await?;
        owner
            .existing_project_assignment
            .store(true, Ordering::SeqCst);
        let bound = fx.bound_chat(&owner).await?;
        let ordinary = owner.create(CreateParams::default()).await?.session_id;
        let root = &fx.index.root;
        let sidecar = meta::meta_path(root, &bound);
        let before = std::fs::read(&sidecar)?;

        for key in ["", KEY, "other"] {
            assert!(matches!(
                owner.set_project(move_to(&bound, key)).await,
                Err(PortError::Denied(_))
            ));
        }
        assert!(matches!(
            owner.set_existing_project(move_to(&bound, "other")).await,
            Err(PortError::Denied(_))
        ));
        assert!(matches!(
            owner.set_project(move_to(&ordinary, KEY)).await,
            Err(PortError::Denied(_))
        ));
        // The lookup that may create a folder was never asked.
        assert_eq!(fx.index.resolved.load(Ordering::SeqCst), 0);
        assert_eq!(std::fs::read(&sidecar)?, before);
        assert!(!meta::meta_path(root, &ordinary).exists());
        Ok(())
    }

    #[tokio::test]
    async fn running_agents_delay_a_changed_project_and_refuse_its_deletion() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let owner = fx.granted().await?;
        let id = owner.create(CreateParams::default()).await?.session_id;
        let part = PartId::parse(&"2".repeat(64))?;
        harw_session_store::bind_session(
            &fx.index.root,
            &id,
            &harw_session_store::PartId::parse(part.as_str())?,
        )?;
        let inner = &fx.host.inner;
        let share = inner.profile.as_ref().ok_or("missing share")?;
        let slot = inner.slot(&id)?;
        slot.lock()?.driver_head = Some(0);

        fx.driver.running.store(true, Ordering::SeqCst);
        assert!(matches!(
            inner.check_project_chats_idle(share, &part),
            Err(HostError::Busy(_))
        ));
        inner.refresh_project_chats(share, &view(2)?);
        assert_eq!(fx.driver.forgotten.load(Ordering::SeqCst), 0);
        assert!(slot.lock()?.core_outdated);
        assert_eq!(slot.lock()?.driver_head, Some(0));

        fx.driver.running.store(false, Ordering::SeqCst);
        inner.check_project_chats_idle(share, &part)?;
        inner.refresh_project_chats(share, &view(3)?);
        assert_eq!(fx.driver.forgotten.load(Ordering::SeqCst), 1);
        assert!(!slot.lock()?.core_outdated);
        assert_eq!(slot.lock()?.driver_head, None);
        Ok(())
    }

    #[tokio::test]
    async fn readers_of_a_changed_project_rebuild_their_context() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let owner = fx.granted().await?;
        let inner = &fx.host.inner;
        let share = inner.profile.as_ref().ok_or("missing share")?;
        let mut slots = Vec::new();
        for _ in 0..3 {
            let id = owner.create(CreateParams::default()).await?.session_id;
            let slot = inner.slot(&id)?;
            slot.lock()?.driver_head = Some(0);
            slots.push(slot);
        }
        let [idle, parked, stranger] = slots.as_slice() else {
            return Err("three chats expected".into());
        };
        parked.lock()?.parked = true;
        fx.index
            .readers
            .lock()
            .map_err(|_| "poisoned")?
            .extend([idle.id.clone(), parked.id.clone()]);

        inner.refresh_project_chats(share, &view(2)?);
        assert_eq!(idle.lock()?.driver_head, None);
        assert!(!idle.lock()?.core_outdated);
        // Its approval stays open; the first turn after it rebuilds.
        assert_eq!(parked.lock()?.driver_head, Some(0));
        assert!(parked.lock()?.core_outdated);
        assert_eq!(stranger.lock()?.driver_head, Some(0));
        assert!(!stranger.lock()?.core_outdated);
        assert_eq!(fx.driver.forgotten.load(Ordering::SeqCst), 1);

        // An ordinary project has no readers, whatever cannot be read.
        fx.index.unreadable.store(true, Ordering::SeqCst);
        let mut ordinary = view(3)?;
        ordinary.part_id = None;
        inner.refresh_project_chats(share, &ordinary);
        assert_eq!(stranger.lock()?.driver_head, Some(0));
        assert!(!stranger.lock()?.core_outdated);
        assert_eq!(fx.driver.forgotten.load(Ordering::SeqCst), 1);

        inner.refresh_project_chats(share, &view(3)?);
        assert_eq!(stranger.lock()?.driver_head, None);
        Ok(())
    }

    #[tokio::test]
    async fn the_released_reads_of_a_chat_go_before_its_record() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let owner = fx.granted().await?;
        let id = fx.bound_chat(&owner).await?;
        let inner = &fx.host.inner;
        let share = inner.profile.as_ref().ok_or("missing share")?;
        std::fs::remove_file(meta::meta_path(&fx.index.root, &id))?;

        fx.index.stuck.store(true, Ordering::SeqCst);
        assert!(!inner.remove_chat_record(share, &id));
        assert!(inner.records.load(&id)?.is_some());

        fx.index.stuck.store(false, Ordering::SeqCst);
        assert!(inner.remove_chat_record(share, &id));
        assert!(inner.records.load(&id)?.is_none());
        assert_eq!(fx.forgotten()?, [id]);
        Ok(())
    }

    fn deletion(delete_chats: bool) -> TestResult<ProjectMemoryDeleteParams> {
        Ok(ProjectMemoryDeleteParams {
            target: ProjectMemoryTarget {
                project_key: KEY.into(),
                instance_id: None,
            },
            project_id: ProjectId::parse(&"1".repeat(32))?,
            part_id: PartId::parse(&"2".repeat(64))?,
            expected_revision: 1,
            name: "Garden".into(),
            delete_chats,
            confirmation: None,
        })
    }

    #[tokio::test]
    async fn a_running_chat_refuses_its_deletion_before_anyone_confirms_it() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let owner = fx.granted().await?;
        fx.bound_chat(&owner).await?;

        fx.driver.running.store(true, Ordering::SeqCst);
        assert!(matches!(
            owner.run_project_memory_delete(deletion(true)?).await,
            Err(PortError::Busy(_))
        ));
        // Without the chats only the confirmed request is checked, as before.
        assert!(matches!(
            owner.run_project_memory_delete(deletion(false)?).await?,
            ProjectMemoryChange::ConfirmationRequired { .. }
        ));
        assert_eq!(fx.writes(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn deleted_chats_leave_the_host_and_kept_ones_stay() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let owner = fx.granted().await?;
        let id = fx.bound_chat(&owner).await?;
        let ordinary = owner.create(CreateParams::default()).await?.session_id;
        let (_, mut frames) = owner.attach(attach_to(&id)).await?;
        let inner = &fx.host.inner;
        let held = inner.slot(&id)?;
        inner.records.save_limits(&id, &SessionLimits::default())?;

        for (delete_chats, gone) in [(false, false), (true, true)] {
            let mut params = deletion(delete_chats)?;
            let ProjectMemoryChange::ConfirmationRequired { challenge } =
                owner.run_project_memory_delete(params.clone()).await?
            else {
                return Err("expected a confirmation request".into());
            };
            params.confirmation = Some(challenge.confirmation);
            let change = owner.run_project_memory_delete(params).await?;
            assert!(matches!(change, ProjectMemoryChange::Applied { .. }));
            assert_eq!(inner.records.load(&id)?.is_none(), gone);
            assert_eq!(inner.loaded_slot(&id).is_none(), gone);
        }
        assert!(inner.records.load_limits(&id)?.is_none());
        // This index deleted no files, so what the chat read is still known.
        assert!(fx.forgotten()?.is_empty());
        assert!(matches!(inner.slot(&id), Err(HostError::NotFound)));
        assert!(inner.records.load(&ordinary)?.is_some());
        assert!(inner.loaded_slot(&ordinary).is_some());

        // Whoever still holds the slot can neither use nor store it.
        assert_eq!(held.lock()?.record.state, HostedState::Closed);
        inner.save(&mut *held.lock()?);
        assert!(inner.records.load(&id)?.is_none());
        let mut closed = false;
        while let Some(frame) = frames.next().await? {
            closed |= matches!(
                frame.frame,
                SessionFrame::Session(SessionEvent::SessionClosed { .. })
            );
        }
        assert!(closed);
        Ok(())
    }

    #[tokio::test]
    async fn a_new_start_forgets_only_the_chats_that_were_deleted() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let owner = fx.granted().await?;
        let deleted = fx.bound_chat(&owner).await?;
        let described = fx.bound_chat(&owner).await?;
        let written = fx.bound_chat(&owner).await?;
        let damaged = fx.bound_chat(&owner).await?;
        let ordinary = owner.create(CreateParams::default()).await?.session_id;
        let root = &fx.index.root;
        let kept = [&described, &written, &damaged, &ordinary];
        let records = &fx.host.inner.records;
        for id in kept.into_iter().chain([&deleted]) {
            records.save_limits(id, &SessionLimits::default())?;
        }
        // An earlier process deleted the files and then ended.
        for id in [&deleted, &written] {
            std::fs::remove_file(meta::meta_path(root, id))?;
        }
        std::fs::write(meta::meta_path(root, &damaged), b"{")?;
        assert!(meta::load(root, &ordinary)?.is_none());
        let transcripts = MemoryTranscripts::new();
        transcripts.append(TranscriptRecord::new(
            written.clone(),
            ThreadRef::from_str("root"),
            0,
            jiff::Timestamp::now(),
            RecordKind::Turn,
            serde_json::Value::Null,
        ));

        // The project is usable again, so its chats have a badge.
        assert!(fx.index.session_badge(&deleted)?.is_some());
        let restarted = SessionHost::open_with_profile(
            HostConfig::new(fx.state.path().to_path_buf()),
            Arc::clone(&fx.driver) as Arc<dyn TurnDriver>,
            Arc::new(transcripts),
            Arc::clone(&fx.approvals) as Arc<dyn crate::approvals::ApprovalBackend>,
            crate::tool_host::ToolHost::disabled(),
            share(ShareMode::Continue, &fx.tenant, &fx.index),
        )?;
        let records = &restarted.inner.records;
        assert!(records.load(&deleted)?.is_none());
        assert!(records.load_limits(&deleted)?.is_none());
        assert_eq!(fx.forgotten()?, std::slice::from_ref(&deleted));
        for id in kept {
            assert!(records.load(id)?.is_some());
            assert!(records.load_limits(id)?.is_some());
        }
        // Still no ordinary chat.
        assert_eq!(session_part(root, &deleted)?, Some(part()?));
        Ok(())
    }

    const QUERY: [&str; 2] = [features::PROJECTS, PROJECT_MEMORY_VISITS_V1];
    const FILES: [&str; 2] = [features::SESSION_FILES_V1, PROJECT_MEMORY_VISITS_V1];

    #[tokio::test]
    async fn the_query_visit_of_the_owner_shows_projects_chats_and_history() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let id = fx.bound_chat(&fx.granted().await?).await?;
        let query = ClientChannel::SessionQuery;
        let phone = on_phone(fx.owner())?;

        let (visit, names) = fx.visit(query, phone.clone(), &QUERY).await?;
        assert_eq!(names, QUERY);
        let projects = visit.projects(ProjectsParams::default()).await?.projects;
        let [project] = projects.as_slice() else {
            return Err("expected exactly the isolated project".into());
        };
        assert_eq!(project.project_key, KEY);
        assert!(project.memory.is_some());
        let page = visit.page(PageParams::default()).await?;
        let [row] = page.sessions.as_slice() else {
            return Err("expected exactly the bound chat".into());
        };
        assert_eq!(row.session_id, id);
        assert!(row.memory.is_some());
        visit.history(history_of(&id)).await?;

        // An older phone gets exactly what it asks for and sees nothing new.
        let (older, names) = fx.visit(query, phone, &[features::PROJECTS]).await?;
        assert_eq!(names, [features::PROJECTS]);
        let projects = older.projects(ProjectsParams::default()).await?.projects;
        assert!(projects.is_empty());
        assert!(older.page(PageParams::default()).await?.sessions.is_empty());
        not_found("history", older.history(history_of(&id)).await);

        fx.index.locked.store(true, Ordering::SeqCst);
        not_found("locked history", visit.history(history_of(&id)).await);
        Ok(())
    }

    #[tokio::test]
    async fn the_attachment_visit_needs_the_name_for_a_bound_chat() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let id = fx.bound_chat(&fx.granted().await?).await?;
        let files = ClientChannel::Attachments;
        let phone = on_phone(fx.owner())?;

        let (visit, names) = fx.visit(files, phone.clone(), &FILES).await?;
        assert_eq!(names, FILES);
        assert_eq!(visit.file_begin(file_for(&id)).await?.offset, 0);

        let (older, names) = fx.visit(files, phone, &FILES[..1]).await?;
        assert_eq!(names, FILES[..1]);
        not_found("file_begin", older.file_begin(file_for(&id)).await);
        Ok(())
    }

    #[tokio::test]
    async fn no_visit_manages_a_project() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let target = ProjectMemoryTarget {
            project_key: KEY.into(),
            instance_id: None,
        };
        let create = ProjectCreateParams {
            request_id: "r-1".into(),
            name: "Garden".into(),
            memory: ProjectMemoryChoice::Isolated,
            read_general: false,
            read_projects: false,
            released: false,
            instance_id: None,
            confirmation: None,
        };
        let relink = ProjectMemoryRelinkParams {
            project_key: KEY.into(),
            project_id: ProjectId::parse(&"1".repeat(32))?,
            expected_revision: 1,
            decision: ProjectFolderDecision::Moved,
            confirmation: None,
        };
        for (channel, names) in [
            (ClientChannel::SessionQuery, QUERY),
            (ClientChannel::Attachments, FILES),
        ] {
            let (visit, _) = fx.visit(channel, on_phone(fx.owner())?, &names).await?;
            assert!(visit.project_memory_granted());
            for refusal in [
                visit.run_project_create(create.clone()).await.err(),
                visit.run_project_memory(target.clone()).await.err(),
                visit.run_project_memory_sources(target.clone()).await.err(),
                visit.run_project_memory_update(update(true)?).await.err(),
                visit.run_project_memory_relink(relink.clone()).await.err(),
                visit.run_project_memory_delete(deletion(true)?).await.err(),
            ] {
                assert_eq!(refusal, Some(PortError::Denied(DENIED_FEATURE.into())));
            }
        }
        assert_eq!(fx.writes(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn an_ordinary_connection_announces_the_visits_only_to_a_manager() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let both = [features::PROJECT_MEMORY_V1, PROJECT_MEMORY_VISITS_V1];
        assert_eq!(fx.announced(fx.owner(), &both).await?, both);
        assert_eq!(fx.announced(fx.owner(), &both[..1]).await?, both[..1]);
        assert!(fx.announced(fx.owner(), &both[1..]).await?.is_empty());
        let maintainer = scoped(2, PermissionTier::Maintainer, &fx.tenant);
        assert!(fx.announced(maintainer, &both).await?.is_empty());

        fx.index.plain.store(true, Ordering::SeqCst);
        assert!(fx.announced(fx.owner(), &both).await?.is_empty());
        let read_only = fixture(ShareMode::Read)?;
        let names = read_only.announced(read_only.owner(), &both).await?;
        assert!(names.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn only_the_owner_reads_and_only_on_the_four_visits() -> TestResult {
        let fx = fixture(ShareMode::Continue)?;
        let minor = PROJECT_MEMORY_WIRE_MINOR;
        let open = |fx: &Fixture, identity, channel| {
            fx.host
                .connect_client_domain(identity, channel, Arc::new(|write| write()))
        };
        let query = ClientChannel::SessionQuery;
        let (events, control) = (ClientChannel::JobEvents, ClientChannel::JobControl);
        let caps = query.domain_caps();
        for channel in harw_protocol::channel::CLIENT_DOMAINS {
            let visit = open(&fx, on_phone(fx.owner())?, channel)?;
            assert_eq!(
                visit.project_memory_visits_available(caps, minor, &[]),
                [query, ClientChannel::Attachments, events, control].contains(&channel)
            );
            // Watching jobs needs no steer; everything else does.
            assert_eq!(
                visit.project_memory_visits_available(ClientCaps::OBSERVE, minor, &[]),
                channel == events
            );
            // Asking for the managing feature changes nothing on a visit.
            assert!(!visit.project_memory_available(caps, minor));
            let managing = [features::PROJECT_MEMORY_V1.to_owned()];
            assert!(!visit.project_memory_negotiated(&managing));
        }

        let mut visit = open(&fx, on_phone(fx.owner())?, query)?;
        assert!(!visit.project_memory_visits_available(ClientCaps::OBSERVE, minor, &[]));
        assert!(!visit.project_memory_visits_available(caps, minor - 1, &[]));
        visit.identity.agent = uia(3, &[]).agent;
        assert!(!visit.project_memory_visits_available(caps, minor, &[]));

        let maintainer = scoped(2, PermissionTier::Maintainer, &fx.tenant);
        let visit = open(&fx, on_phone(maintainer)?, query)?;
        assert!(!visit.project_memory_visits_available(caps, minor, &[]));
        let read_only = fixture(ShareMode::Read)?;
        for channel in [query, events, control] {
            let visit = open(&read_only, on_phone(read_only.owner())?, channel)?;
            assert!(!visit.project_memory_visits_available(caps, minor, &[]));
        }
        Ok(())
    }
}
