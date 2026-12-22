//! An owner may release timing metadata and controls to one enrolled
//! device. This path cannot select a source or post a message. Only a device
//! with the `manage` release can raise the contact mode, after its own review.
//! The notice inbox has its own release and shares only the checks below.

mod change;
mod contact;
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
        AssistantOutreachResult as Outcome, DefinitionRef,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantNotebookWitness, AssistantOutreachProvider, HostError,
    SessionHost, membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord,
    uia_grants::UNTIL_REVOKED,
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
pub(crate) use contact::install_contact;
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
    let fleet = Fleet::new(home, remote, pinned, profile, instances)?;
    host.install_persistent_uia_outreach(Arc::new(fleet))
}

type Projection = (Reply, Box<dyn AssistantNotebookWitness>);

struct Fleet(HashMap<AssistantInstanceRef, Source>);

impl Fleet {
    fn new(
        home: &Path,
        remote: &Path,
        pinned: &File,
        profile: &str,
        instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>)>,
    ) -> Result<Self, HostError> {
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
        Ok(Self(sources))
    }

    fn visit<'a>(
        &'a self,
        admission: &'a AssistantAdmission,
        record: &'a PersonalUiaRecord,
    ) -> Result<Visit<'a>, HostError> {
        Ok(Visit {
            source: self
                .0
                .get(admission.instance())
                .ok_or(HostError::NotFound)?,
            record,
            member: admission.member(),
            revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
        })
    }
}

impl AssistantOutreachProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        self.visit(admission, record)?.execute(request, attached)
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
        self.binding_at(purpose, self.source.instance.coordinator.epoch)
    }

    /// `epoch` is the live one, or the earlier one of a release until revoked.
    fn binding_at(&self, purpose: &str, epoch: NonZeroU64) -> Result<ContentDigest, HostError> {
        let mut instance = self.source.instance.clone();
        instance.coordinator.epoch = epoch;
        digest(&(
            purpose,
            &self.source.profile,
            self.source.identity,
            identity(&self.source.directory)?,
            &instance,
            owner(self.record, self.member)?,
            self.record,
            self.revision,
            self.expires_at,
        ))
    }

    /// Start of the host to store with a new release. Only one until revoked
    /// keeps it.
    pub(super) fn lasting_epoch(&self) -> Option<NonZeroU64> {
        (self.expires_at == UNTIL_REVOKED).then_some(self.source.instance.coordinator.epoch)
    }

    /// A release until revoked outlives a new start of the same host. Every
    /// other one stays bound to its exact epoch, and an epoch before that of
    /// the release never matches.
    pub(super) fn released(
        &self,
        purpose: &str,
        binding: ContentDigest,
        epoch: Option<NonZeroU64>,
    ) -> Result<bool, HostError> {
        let live = self.source.instance.coordinator.epoch;
        let epoch = epoch
            .filter(|own| self.expires_at == UNTIL_REVOKED && *own <= live)
            .unwrap_or(live);
        Ok(binding == self.binding_at(purpose, epoch)?)
    }

    /// The request names exactly this instance, definition and grant.
    fn names(
        &self,
        instance: &AssistantInstanceRef,
        definition: &DefinitionRef,
        config_revision: NonZeroU64,
        grant_revision: NonZeroU64,
    ) -> bool {
        *instance == self.source.instance
            && *definition == self.record.definition
            && config_revision == self.record.config_revision
            && grant_revision == self.revision
    }

    fn access(&self, store: &Outbox, sharing: Option<NonZeroU64>) -> Result<usize, HostError> {
        // Every device has at most one row.
        let slot = store
            .sharing
            .iter()
            .position(|row| {
                row.device == self.member.device
                    && row.expires_at == self.expires_at
                    && sharing.is_none_or(|revision| row.revision == revision)
            })
            .ok_or(HostError::Revoked)?;
        let row = &store.sharing[slot];
        if !self.released(RELEASE, row.binding, row.epoch)? {
            return Err(HostError::Revoked);
        }
        Ok(slot)
    }

    fn execute(
        &self,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        request.validate().map_err(|_| HostError::Revoked)?;
        if !attached()
            || !self.names(
                &request.instance,
                &request.definition,
                request.config_revision,
                request.grant_revision,
            )
        {
            return Err(HostError::Revoked);
        }
        self.current()?;
        let directory = &self.source.directory;
        let key = &self.record.instance;
        // Never create a policy or even a lock file for an unenrolled device.
        let sharing = request.sharing_revision;
        self.access(&storage::read::<Outbox>(directory, key)?, sharing)?;
        let mut store = Transaction::<Outbox>::begin(directory, key)?;
        let slot = self.access(&store.data, sharing)?;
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

#[cfg(test)]
mod release_tests {
    use harw_protocol::uia::CoordinatorRef;

    use super::super::tests::{fixture, private_directory};
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn visit<'a>(
        source: &'a Source,
        record: &'a PersonalUiaRecord,
        member: &'a VerifiedUserMembership,
        expires_at: Timestamp,
    ) -> Visit<'a> {
        Visit {
            source,
            record,
            member,
            revision: NonZeroU64::MIN,
            expires_at,
        }
    }

    #[test]
    fn only_a_release_until_revoked_outlives_a_new_start() -> TestResult {
        let (folder, directory) = private_directory()?;
        let (record, member) = fixture()?;
        let shared = NonZeroU64::new(5).ok_or("epoch")?;
        let confirmed = Source {
            home: folder.path().to_owned(),
            remote: folder.path().to_owned(),
            profile: "default".into(),
            identity: identity(&directory)?,
            instance: AssistantInstanceRef {
                key: record.instance.clone(),
                coordinator: CoordinatorRef {
                    epoch: shared,
                    node: record.coordinator_node.clone(),
                    key_fingerprint: record.coordinator_key,
                },
            },
            directory: Arc::new(directory),
        };
        let at = |epoch| -> TestResult<Source> {
            let mut source = confirmed.clone();
            source.instance.coordinator.epoch = NonZeroU64::new(epoch).ok_or("epoch")?;
            Ok(source)
        };
        let first = visit(&confirmed, &record, &member, UNTIL_REVOKED);
        let binding = first.binding(RELEASE)?;
        let epoch = first.lasting_epoch();
        assert_eq!(epoch, Some(shared));
        let holds = |visit: &Visit<'_>| visit.released(RELEASE, binding, epoch);
        for (live, expected) in [(4, false), (5, true), (9, true)] {
            let source = at(live)?;
            let visit = visit(&source, &record, &member, UNTIL_REVOKED);
            assert_eq!(holds(&visit)?, expected);
            // From before the epoch was stored.
            assert_eq!(visit.released(RELEASE, binding, None)?, live == 5);
        }

        // With an end, a stored epoch changes nothing.
        let end = Timestamp::from_second(1_000_000)?;
        let timed = visit(&confirmed, &record, &member, end);
        assert!(timed.lasting_epoch().is_none());
        let bound = timed.binding(RELEASE)?;
        assert!(timed.released(RELEASE, bound, epoch)?);
        let live = at(9)?;
        assert!(!visit(&live, &record, &member, end).released(RELEASE, bound, epoch)?);
        assert!(!holds(&visit(&live, &record, &member, end))?);

        // The later start still needs everything else unchanged.
        let mut enrolled = member.clone();
        enrolled.key_fingerprint = [18; 32];
        assert!(!holds(&visit(&live, &record, &enrolled, UNTIL_REVOKED))?);
        let mut changed = record.clone();
        changed.config_revision = shared;
        assert!(!holds(&visit(&live, &changed, &member, UNTIL_REVOKED))?);
        let mut foreign = live.clone();
        foreign.profile = "other".into();
        assert!(!holds(&visit(&foreign, &record, &member, UNTIL_REVOKED))?);
        let mut foreign = live.clone();
        foreign.instance.coordinator.key_fingerprint = [9; 32];
        assert!(!holds(&visit(&foreign, &record, &member, UNTIL_REVOKED))?);
        let mut regranted = visit(&live, &record, &member, UNTIL_REVOKED);
        regranted.revision = shared;
        assert!(!holds(&regranted)?);
        let current = visit(&live, &record, &member, UNTIL_REVOKED);
        assert!(!current.released("another purpose", binding, epoch)?);
        Ok(())
    }
}
