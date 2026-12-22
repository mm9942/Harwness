//! Explicit, read-only projection of an intact setup handoff. This reader
//! cannot invoke setup, refresh health, edit a note or request credentials.

mod automation;
mod notebook;
mod planning;
mod scheduling;
mod work;
#[cfg(test)]
pub(crate) use automation::automation_fixture;
#[cfg(test)]
pub(crate) use notebook::workbench_fixture;
#[cfg(test)]
pub(crate) use planning::planning_fixture;
#[cfg(test)]
pub(crate) use scheduling::scheduling_fixture;
pub(crate) use work::{ScheduledOutcome, ScheduledRun, ScheduledWork};

use std::{
    collections::HashMap,
    fs::File,
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_fsutil::{ensure_owned_directory, open_dir_at};
use harw_knowledge::workbench::assistant::{Author, Note};
use harw_ops::workbench::agenda::{Action, Binding, Observation, Status};
use harw_protocol::{
    PortError,
    uia::{
        AssistantInstanceRef, AssistantSetupHandoff, AssistantSetupHealth, AssistantSetupProposal,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantNotebookWitness, AssistantSetupProjection, AssistantSetupProvider,
    HostError, SessionHost, membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord,
};
use harw_types::ContentDigest;
use jiff::Timestamp;

use crate::{
    personal_uia_grant::require_delegate_owner,
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::personal_uia::load_profile,
};

use super::{
    Owner, Session, digest, notebook_binding, notebook_scope, setup_content, standing_approval,
    store::{Snapshot, State},
};

/// Kept in encrypted custody, outside the shared note text, agenda and
/// routing header. The enrollment digest includes the exact send grant.
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pending {
    source: ContentDigest,
    enrollment: ContentDigest,
    authority: ContentDigest,
    proposal: AssistantSetupProposal,
}

impl Pending {
    pub(super) fn retain(&self, state: &State, now: Timestamp) -> bool {
        self.proposal.expires_at() > now
            && state
                .enrolled
                .iter()
                .any(|binding| binding.digest == self.enrollment)
            && latest(state).is_some_and(|(_, source)| source == self.source)
    }
}

fn authority(
    binding: &Binding,
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
) -> Result<ContentDigest, HostError> {
    digest(&("harw.setup.proposal.owner/v1", binding, record, epoch))
}

#[derive(Clone, Copy)]
pub(crate) struct Transfer(pub ContentDigest, pub Option<AssistantSetupProposal>);

impl From<ContentDigest> for Transfer {
    fn from(source: ContentDigest) -> Self {
        Self(source, None)
    }
}

impl Transfer {
    pub(super) fn approval(
        self,
        note_proof: ContentDigest,
        owner: &Owner<'_>,
        binding: &Binding,
    ) -> Result<(ContentDigest, Option<Pending>), HostError> {
        let Some(proposal) = self.1 else {
            return Ok((note_proof, None));
        };
        let pending = Pending {
            source: self.0,
            enrollment: binding.digest,
            authority: authority(binding, owner.record, owner.epoch)?,
            proposal,
        };
        let proof = digest(&("harw.setup.handoff.approval/v1", note_proof, pending))?;
        Ok((proof, Some(pending)))
    }
}

#[derive(Clone)]
pub(crate) struct Source {
    pub(crate) home: PathBuf,
    pub(crate) remote: PathBuf,
    pub(crate) profile: String,
    pub(crate) identity: (u64, u64),
    pub(crate) instance: AssistantInstanceRef,
    pub(crate) directory: Arc<File>,
}

pub(super) struct Opened<'a> {
    pub(super) session: Session<'a>,
    pub(super) snapshot: Snapshot,
    pub(super) binding: Binding,
    pub(super) scope: ContentDigest,
}

pub(crate) fn identity(file: &File) -> Result<(u64, u64), HostError> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

impl Source {
    pub(crate) fn current(&self) -> Result<(), HostError> {
        if harw_home::active_profile_name(&self.home) != self.profile
            || !matches!(self.remote.join("private-writer-v1").symlink_metadata(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(HostError::Revoked);
        }
        let remote = open_private(&self.remote)?;
        if identity(&remote)? != self.identity {
            return Err(HostError::Revoked);
        }
        let key = &self.instance.key;
        let slot = load_profile(&remote)?.slot(key).ok_or(HostError::Revoked)?;
        let state = open_dir_at(remote.as_fd(), Path::new(STORE))?;
        ensure_owned_directory(&state)?;
        let live = slot.open_root(&state, key)?;
        if identity(&live)? != identity(&self.directory)? {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    pub(super) fn open(
        &self,
        record: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
    ) -> Result<Opened<'_>, HostError> {
        if !record.is_active()
            || record.instance != self.instance.key
            || record.coordinator_node != self.instance.coordinator.node
            || record.coordinator_key != self.instance.coordinator.key_fingerprint
            || Timestamp::now() >= expires_at
        {
            return Err(HostError::Revoked);
        }
        self.current()?;
        require_delegate_owner(&self.remote, member)?;
        let snapshot = Snapshot::capture(&self.directory)?;
        let scope = notebook_scope(record)?;
        let session = Session::existing(&self.directory, scope)?.ok_or(HostError::Revoked)?;
        let mut matches = session
            .state
            .enrolled
            .iter()
            .filter(|row| row.device == member.device);
        let selected = matches.next().ok_or(HostError::Revoked)?;
        let binding = notebook_binding(
            scope,
            selected.enrollment,
            &self.profile,
            self.identity,
            member,
            revision,
            expires_at,
        )?;
        if selected != &binding || matches.next().is_some() {
            return Err(HostError::Revoked);
        }
        snapshot.confirm(&self.directory)?;
        Ok(Opened {
            session,
            binding,
            snapshot,
            scope,
        })
    }

    fn project(
        &self,
        record: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
    ) -> Result<AssistantSetupProjection, HostError> {
        let Opened {
            scope,
            session,
            binding,
            snapshot,
        } = self.open(record, member, revision, expires_at)?;
        let current = authority(&binding, record, self.instance.coordinator.epoch)?;
        let (handoff, until) = project(&session.state, scope, &binding, expires_at, current)?;
        snapshot.confirm(&self.directory)?;
        if Timestamp::now() >= until {
            return Err(HostError::Revoked);
        }
        Ok(AssistantSetupProjection {
            handoff,
            witness: Box::new(Witness {
                source: self.clone(),
                snapshot,
                until,
            }),
        })
    }
}

/// A missing handoff is an authorized empty read. An edited, archived or
/// deleted note, a reused note ID and a title copied by an owner do not count.
pub(super) fn latest(state: &State) -> Option<(&Note, ContentDigest)> {
    state
        .notes
        .search("setup", false)
        .into_iter()
        .filter_map(|note| {
            let Author::Setup { receipt } = &note.current.author else {
                return None;
            };
            (note.current.revision == 1
                && note.id.as_str() == format!("setup-{receipt}")
                && note.current.content.as_ref() == Some(&setup_content(*receipt)))
            .then_some((note, *receipt))
        })
        .max_by_key(|(note, _)| note.current.at)
}

fn project(
    state: &State,
    scope: ContentDigest,
    binding: &Binding,
    expires_at: Timestamp,
    current: ContentDigest,
) -> Result<(Option<AssistantSetupHandoff>, Timestamp), HostError> {
    let Some((note, receipt)) = latest(state) else {
        return Ok((None, expires_at));
    };
    let source = note.source().ok_or(HostError::Revoked)?;
    let now = Timestamp::now();
    let mut health: Option<AssistantSetupHealth> = None;
    let mut until = expires_at;
    for entry in &state.agenda.entries {
        if &entry.binding != binding
            || entry.plan.source != source
            || !matches!(&entry.plan.action, Action::SetupHealth { receipt: expected, .. }
                if *expected == receipt)
            || !matches!(entry.status, Status::Scheduled | Status::Finished)
            || now >= entry.plan.expires_at
        {
            continue;
        }
        if entry.approval != standing_approval(scope, binding, &entry.plan)?
            || entry.plan.expires_at > expires_at
        {
            return Err(HostError::Revoked);
        }
        // Never fall back to an older passing observation after a failed run.
        let Some(run) = entry.runs.last() else {
            continue;
        };
        let Observation::Setup(item) = &run.observation else {
            continue;
        };
        if item.receipt != receipt
            || item.observed_at < note.current.at
            || item.observed_at > run.completed_at
            || run.completed_at > now
        {
            return Err(HostError::Revoked);
        }
        if health
            .as_ref()
            .is_none_or(|old| old.observed_at < item.observed_at)
        {
            health = Some(AssistantSetupHealth {
                observed_at: item.observed_at,
                local_configuration_valid: item.local_configuration_valid,
                auth_file_private: item.auth_file_private,
                local_storage_ready: item.local_storage_ready,
                configured_model_available: item.configured_model_available,
                configured_uia_installed: item.configured_uia_installed,
            });
            until = entry.plan.expires_at;
        }
    }
    let proposal = state
        .setup_proposal
        .filter(|pending| {
            pending.source == receipt
                && pending.enrollment == binding.digest
                && pending.authority == current
                && pending.proposal.expires_at() > now
        })
        .map(|pending| pending.proposal);
    if let Some(item) = proposal {
        until = until.min(item.expires_at());
    }
    Ok((
        Some(AssistantSetupHandoff {
            handed_off_at: note.current.at,
            health,
            proposal,
        }),
        until,
    ))
}

pub(super) struct Witness {
    pub(super) source: Source,
    pub(super) snapshot: Snapshot,
    pub(super) until: Timestamp,
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        self.source.current().map_err(|_| PortError::Revoked)?;
        let _held = self
            .snapshot
            .hold(&self.source.directory)
            .map_err(|_| PortError::Revoked)?;
        if Timestamp::now() >= self.until {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}

struct Fleet(HashMap<AssistantInstanceRef, Source>);

impl AssistantSetupProvider for Fleet {
    fn read_setup(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
    ) -> Result<AssistantSetupProjection, HostError> {
        self.0
            .get(admission.instance())
            .ok_or(HostError::Revoked)?
            .project(
                record,
                admission.member(),
                admission.grant_revision(),
                admission.expires_at(),
            )
    }
}

fn fleet(
    home: &Path,
    remote: &Path,
    pinned: &File,
    profile: &str,
    instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>)>,
) -> Result<Fleet, HostError> {
    let mut sources = HashMap::new();
    let identity = identity(pinned)?;
    for (instance, directory) in instances {
        let source = Source {
            home: home.to_owned(),
            remote: remote.to_owned(),
            profile: profile.to_owned(),
            identity,
            instance: instance.clone(),
            directory,
        };
        if sources.insert(instance, source).is_some() {
            return Err(HostError::Revoked);
        }
    }
    Ok(Fleet(sources))
}

pub(crate) fn install(
    host: &SessionHost,
    home: &Path,
    remote: &Path,
    pinned: &File,
    profile: &str,
    instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>)>,
) -> Result<(), HostError> {
    let provider = Arc::new(fleet(home, remote, pinned, profile, instances)?);
    host.install_persistent_uia_setup(provider.clone())?;
    host.install_persistent_uia_planning(provider.clone())?;
    host.install_persistent_uia_scheduling(provider.clone())?;
    host.install_persistent_uia_workbench(provider)
}

/// Mounted on its own, so that a failure only disables this kind.
pub(crate) fn install_automation(
    host: &SessionHost,
    home: &Path,
    remote: &Path,
    pinned: &File,
    profile: &str,
    instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>)>,
) -> Result<(), HostError> {
    host.install_persistent_uia_automation(Arc::new(fleet(
        home, remote, pinned, profile, instances,
    )?))
}

#[cfg(test)]
pub(crate) fn fixture(
    home: &Path,
    target: &crate::personal_uia_grant::Target,
) -> Result<AssistantSetupProjection, HostError> {
    super::authorized_owner(home, target, None, |owner| {
        Source {
            home: home.to_owned(),
            remote: target.remote_dir().to_owned(),
            profile: target.profile_name().to_owned(),
            identity: target.directory_identity()?,
            instance: AssistantInstanceRef {
                key: owner.record.instance.clone(),
                coordinator: harw_protocol::uia::CoordinatorRef {
                    node: owner.record.coordinator_node.clone(),
                    key_fingerprint: owner.record.coordinator_key,
                    epoch: owner.epoch,
                },
            },
            directory: Arc::new(owner.dir.try_clone()?),
        }
        .project(
            owner.record,
            target.member(),
            owner.grant.revision,
            owner.grant.expires_at,
        )
    })
}

#[cfg(test)]
mod tests;
