//! The host holds the authenticated connection, membership, device grant,
//! coordinator epoch and catalog guards. The store guard serializes access
//! to the device enrollment, selection, individual grants and facts.

use std::{collections::HashMap, sync::Arc};

use super::*;
use crate::{
    personal_uia_grant::require_delegate_owner,
    personal_uia_workbench::setup::{Source, identity},
};
use harw_protocol::{PortError, uia::AssistantInstanceRef};
use harw_session_host::{
    AssistantAdmission, AssistantMemoryProvider, AssistantNotebookWitness, SessionHost,
};

struct Fleet(HashMap<AssistantInstanceRef, Source>);

pub(crate) fn install_memory(
    host: &SessionHost,
    home: &Path,
    remote: &Path,
    pinned: &File,
    profile: &str,
    instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>)>,
) -> Result<(), HostError> {
    let identity = identity(pinned)?;
    let mut sources = HashMap::new();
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
    host.install_persistent_uia_memory(Arc::new(Fleet(sources)))
}

fn current(
    source: &Source,
    record: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
) -> Result<(), HostError> {
    if !record.is_active()
        || !crate::personal_uia_lifecycle::hosted_here(&source.home, record)
        || record.instance != source.instance.key
        || record.coordinator_node != source.instance.coordinator.node
        || record.coordinator_key != source.instance.coordinator.key_fingerprint
    {
        return Err(HostError::Revoked);
    }
    source.current()?;
    require_delegate_owner(&source.remote, member)
}

impl AssistantMemoryProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &AssistantMemoryRequest,
        attached: &dyn Fn() -> bool,
    ) -> Result<(AssistantMemoryReply, Box<dyn AssistantNotebookWitness>), HostError> {
        if admission.instance() != &request.instance
            || admission.grant_revision() != request.grant_revision
        {
            return Err(HostError::Revoked);
        }
        let source = self.0.get(admission.instance()).ok_or(HostError::Revoked)?;
        let member = admission.member();
        let context = Context {
            home: &source.home,
            instance: &source.directory,
            catalog: record,
            member,
            identity: Identity::from_member(member),
            send: None,
            processor: None,
            source_epoch: Some(admission.instance().coordinator.epoch),
            now: Timestamp::now(),
        };
        let binding = digest(&(source.profile.as_str(), source.identity, record))?;
        let (reply, snapshot) = review(&context, binding, admission.expires_at(), request, || {
            current(source, record, member)?;
            if !attached() {
                return Err(HostError::Revoked);
            }
            Ok(())
        })?;
        let witness = Witness {
            source: source.clone(),
            member: member.clone(),
            record: record.clone(),
            snapshot,
            deadline: reply.expires_at,
        };
        Ok((reply, Box::new(witness)))
    }
}

pub(super) struct Snapshot {
    scope: ContentDigest,
    projects: Vec<project::Project>,
    expiry: Timestamp,
}

pub(super) fn review(
    context: &Context<'_>,
    binding: ContentDigest,
    until: Timestamp,
    request: &AssistantMemoryRequest,
    recheck: impl Fn() -> Result<(), HostError>,
) -> Result<(AssistantMemoryReply, Snapshot), HostError> {
    request.validate().map_err(|_| unavailable())?;
    let record = context.catalog;
    if !record.is_active()
        || record.instance != request.instance.key
        || record.coordinator_node != request.instance.coordinator.node
        || record.coordinator_key != request.instance.coordinator.key_fingerprint
        || request.config_revision != record.config_revision
        || request.definition != record.definition
        || context.source_epoch != Some(request.instance.coordinator.epoch)
        || context.now >= until
    {
        return Err(HostError::Revoked);
    }
    recheck()?;
    let namespace = Namespace::new(record, context.member, Mode::Hosted)?;
    let mut store = store::Store::existing(context.instance, &namespace, request.action.writes())?;
    let mut state = store.read()?;
    let mut enrollment = state
        .clients
        .get(&context.identity.slot()?)
        .cloned()
        .ok_or(HostError::Revoked)?;
    if enrollment.identity != context.identity
        || enrollment.binding != binding
        || enrollment.grant_revision != request.grant_revision
        || enrollment.grant_expiry != until
        || enrollment.epoch != request.instance.coordinator.epoch
        || request
            .sharing_revision
            .is_some_and(|revision| revision != enrollment.revision)
        || !enrollment.access.admits(&request.action)
        || context.now >= enrollment.expires_at
    {
        return Err(HostError::Revoked);
    }
    let partial = enrollment.narrow_projects(&state, context, &request.action);
    if enrollment.spaces.is_empty() && enrollment.projects.is_empty() {
        return Err(HostError::Revoked);
    }
    let mut deadline = enrollment.expires_at.min(until);
    let (result, commit) = if request.action.writes() {
        enrollment.stage(context, &mut state, request, store.head(), &mut deadline)?
    } else {
        (
            enrollment.project(&state, context, &request.action, &mut deadline)?,
            false,
        )
    };
    let reply = AssistantMemoryReply {
        instance: request.instance.clone(),
        definition: request.definition.clone(),
        config_revision: request.config_revision,
        grant_revision: request.grant_revision,
        sharing_revision: enrollment.revision,
        checked_at: context.now,
        expires_at: deadline,
        access: enrollment.access,
        writable: enrollment.access.writable(),
        partial,
        result,
    };
    reply.validate_for(request).map_err(|_| unavailable())?;
    // A project on another search page is not a dependency of this frame.
    if let ResultView::Records { rows, .. } = &reply.result {
        enrollment.projects.retain(|project| {
            rows.iter().any(|row| {
                row.project
                    && row.space == project.selector.space
                    && row.fact == project.selector.fact
            })
        });
    }
    let snapshot = Snapshot {
        scope: digest(&state)?,
        projects: enrollment.projects,
        expiry: enrollment.expires_at,
    };
    if commit {
        store.commit(&state, deadline, recheck)?;
    } else {
        store.current()?;
        recheck()?;
    }
    if Timestamp::now() >= deadline {
        return Err(HostError::Revoked);
    }
    Ok((reply, snapshot))
}

struct Witness {
    source: Source,
    member: VerifiedUserMembership,
    record: PersonalUiaRecord,
    snapshot: Snapshot,
    deadline: Timestamp,
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        let namespace = Namespace::new(&self.record, &self.member, Mode::Hosted)
            .map_err(|_| PortError::Revoked)?;
        let context = Context {
            home: &self.source.home,
            instance: &self.source.directory,
            catalog: &self.record,
            member: &self.member,
            identity: Identity::from_member(&self.member),
            send: None,
            processor: None,
            source_epoch: Some(self.source.instance.coordinator.epoch),
            now: Timestamp::now(),
        };
        release(
            &context,
            &namespace,
            &self.snapshot,
            self.deadline,
            || current(&self.source, &self.record, &self.member),
            transmit,
        )
    }
}

/// Any intervening mutation, including a revoke-and-regrant, invalidates the
/// prepared projection. Keep the shared store lock through frame publication.
pub(super) fn release(
    context: &Context<'_>,
    namespace: &Namespace,
    snapshot: &Snapshot,
    deadline: Timestamp,
    recheck: impl FnOnce() -> Result<(), HostError>,
    transmit: &mut dyn FnMut() -> Result<(), PortError>,
) -> Result<(), PortError> {
    let mut store = store::Store::existing(context.instance, namespace, false)
        .map_err(|_| PortError::Revoked)?;
    let state = store.read().map_err(|_| PortError::Revoked)?;
    if digest(&state).map_err(|_| PortError::Revoked)? != snapshot.scope {
        return Err(PortError::Revoked);
    }
    recheck().map_err(|_| PortError::Revoked)?;
    // Project files and the trust registry live outside this store lock.
    // Re-identify even a same-text replacement before publishing a frame.
    if snapshot
        .projects
        .iter()
        .any(|pin| !pin.current(&state, context, snapshot.expiry))
    {
        return Err(PortError::Revoked);
    }
    store.current().map_err(|_| PortError::Revoked)?;
    if Timestamp::now() >= deadline {
        return Err(PortError::Revoked);
    }
    transmit()
}
