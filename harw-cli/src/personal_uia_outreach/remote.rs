//! An owner may release timing metadata and controls to one enrolled
//! device. This path cannot select a source, enable contact or post a message.
//! The notice inbox has its own release and shares only the checks below.

mod change;
mod grant;
mod notices;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::fixture;

use std::{collections::HashMap, fs::File, num::NonZeroU64, path::Path, sync::Arc, time::Instant};

use harw_protocol::{
    PortError,
    uia::{
        ASSISTANT_OUTREACH_REVIEW_SECS, AssistantInstanceRef, AssistantOutreachAction as Action,
        AssistantOutreachChange as Change, AssistantOutreachContact as Contact,
        AssistantOutreachReply as Reply, AssistantOutreachRequest as Request,
        AssistantOutreachResult as Outcome,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantNotebookWitness, AssistantOutreachProvider, HostError,
    SessionHost, membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord,
};
use harw_types::ContentDigest;
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use zeroize::Zeroizing;

use crate::{
    personal_uia_grant::require_delegate_owner,
    personal_uia_workbench::setup::{Source, identity},
};

use super::{
    Outbox, State, Suppression, Transaction, digest, invalid, owner, policy::Opening, storage,
};
pub(super) use grant::{Args, Share, manage, valid_shares};

/// Bound into every stored contact release. Never change it.
const RELEASE: &str = "harw.personal-uia.outreach.release/v1";

pub(crate) fn install(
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
    host.install_persistent_uia_outreach(Arc::new(Fleet(sources)))
}

type Projection = (Reply, Box<dyn AssistantNotebookWitness>);

struct Fleet(HashMap<AssistantInstanceRef, Source>);

impl AssistantOutreachProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let source = self
            .0
            .get(admission.instance())
            .ok_or(HostError::NotFound)?;
        let visit = Visit {
            source,
            record,
            member: admission.member(),
            revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
        };
        visit.execute(request, attached)
    }
}

pub(super) struct Visit<'a> {
    pub(super) source: &'a Source,
    pub(super) record: &'a PersonalUiaRecord,
    pub(super) member: &'a VerifiedUserMembership,
    pub(super) revision: NonZeroU64,
    pub(super) expires_at: Timestamp,
}

impl Visit<'_> {
    pub(super) fn current(&self) -> Result<(), HostError> {
        let source = self.source;
        let instance = &source.instance;
        if !self.record.is_active()
            || !self.record.lifecycle.visible_at(instance.coordinator.epoch)
            || self.record.instance != instance.key
            || self.record.coordinator_node != instance.coordinator.node
            || self.record.coordinator_key != instance.coordinator.key_fingerprint
            || !crate::personal_uia_lifecycle::hosted_here(&source.home, self.record)
            || Timestamp::now() >= self.expires_at
        {
            return Err(HostError::Revoked);
        }
        source.current()?;
        require_delegate_owner(&source.remote, self.member)
    }

    /// `purpose` keeps the releases of different inboxes apart.
    pub(super) fn binding(&self, purpose: &str) -> Result<ContentDigest, HostError> {
        digest(&(
            purpose,
            &self.source.profile,
            self.source.identity,
            identity(&self.source.directory)?,
            &self.source.instance,
            owner(self.record, self.member)?,
            self.record,
            self.revision,
            self.expires_at,
        ))
    }

    fn access(&self, store: &Outbox, request: &Request) -> Result<usize, HostError> {
        let binding = self.binding(RELEASE)?;
        store
            .sharing
            .iter()
            .position(|row| {
                row.device == self.member.device
                    && row.binding == binding
                    && row.expires_at == self.expires_at
                    && request
                        .sharing_revision
                        .is_none_or(|revision| row.revision == revision)
            })
            .ok_or(HostError::Revoked)
    }

    fn execute(
        &self,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        request.validate().map_err(|_| HostError::Revoked)?;
        if !attached()
            || request.instance != self.source.instance
            || request.grant_revision != self.revision
            || request.definition != self.record.definition
            || request.config_revision != self.record.config_revision
        {
            return Err(HostError::Revoked);
        }
        self.current()?;
        let directory = &self.source.directory;
        let key = &self.record.instance;
        // Never create a policy or even a lock file for an unenrolled device.
        self.access(&storage::read::<Outbox>(directory, key)?, request)?;
        let mut store = Transaction::<Outbox>::begin(directory, key)?;
        let slot = self.access(&store.data, request)?;
        let started = Instant::now();
        let now = Timestamp::now();
        let grant = &store.data.sharing[slot];
        let writable = grant.writable;
        let sharing_revision = grant.revision;
        let mut until = now
            .checked_add(SignedDuration::from_secs(ASSISTANT_OUTREACH_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?
            .min(self.expires_at);
        let catalog = super::authority::catalog_digest(self.record)?;
        let result = change::evaluate(
            &mut store.data,
            slot,
            catalog,
            &request.action,
            now,
            &mut until,
        )?;
        let reply = Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: self.revision,
            sharing_revision,
            policy_revision: store.data.revision,
            checked_at: now,
            expires_at: until,
            writable,
            result,
        };
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        let live = || attached() && self.current().is_ok() && fresh(started, now, until);
        if matches!(reply.result, Outcome::Applied { .. }) {
            store.save_guarded(now, until, &live)?;
        }
        let witness = Witness {
            source: self.source.clone(),
            member: self.member.clone(),
            record: self.record.clone(),
            snapshot: snapshot(&store.data)?,
            started,
            checked: now,
            until,
        };
        if !live() {
            return Err(HostError::Revoked);
        }
        Ok((reply, Box::new(witness)))
    }
}

pub(super) fn snapshot<T: Serialize>(data: &T) -> Result<ContentDigest, HostError> {
    let bytes = Zeroizing::new(serde_json::to_vec(data).map_err(|_| invalid())?);
    Ok(ContentDigest::of(&bytes))
}

pub(super) fn fresh(started: Instant, checked: Timestamp, until: Timestamp) -> bool {
    let now = Timestamp::now();
    checked <= now
        && now < until
        && SignedDuration::try_from(started.elapsed())
            .is_ok_and(|age| age < until.duration_since(checked))
}

struct Witness {
    source: Source,
    member: VerifiedUserMembership,
    record: PersonalUiaRecord,
    snapshot: ContentDigest,
    started: Instant,
    checked: Timestamp,
    until: Timestamp,
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        // The enclosing host guard rechecks membership, epoch, catalogue and
        // device rights. Keep the independent policy lock through transmission.
        self.source.current().map_err(|_| PortError::Revoked)?;
        let locked =
            Transaction::<Outbox>::begin(&self.source.directory, &self.source.instance.key)
                .map_err(|_| PortError::Revoked)?;
        if snapshot(&locked.data).map_err(|_| PortError::Revoked)? != self.snapshot
            || self.source.current().is_err()
            || !crate::personal_uia_lifecycle::hosted_here(&self.source.home, &self.record)
            || require_delegate_owner(&self.source.remote, &self.member).is_err()
            || !fresh(self.started, self.checked, self.until)
        {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}
