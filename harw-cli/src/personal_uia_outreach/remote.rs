//! An owner may release timing metadata and controls to one enrolled
//! device. This path cannot post a message. Only a device with the `manage`
//! release can raise the contact mode, allow a topic or switch the daily look
//! back on, each after its own review. A topic needs an outreach right that the
//! owner already gave to exactly this device, and this path never gives one.
//! The notice inbox has its own release and shares only the checks below.

mod change;
mod contact;
mod grant;
mod notices;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::fixture;

use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    num::NonZeroU64,
    path::Path,
    sync::Arc,
    time::Instant,
};

use harw_protocol::{
    PortError,
    uia::{
        ASSISTANT_CONTACT_OFFERS, ASSISTANT_OUTREACH_REVIEW_SECS, AssistantContactAction,
        AssistantContactLookBack, AssistantContactLookBackSetting, AssistantContactOffer,
        AssistantContactResult, AssistantContactTopics, AssistantContactTopicsChange,
        AssistantInstanceRef, AssistantOutreachAction as Action, AssistantOutreachChange as Change,
        AssistantOutreachContact as Contact, AssistantOutreachReply as Reply,
        AssistantOutreachRequest as Request, AssistantOutreachResult as Outcome, DefinitionRef,
    },
};
use harw_runtime::personal_recall::processor_route_for_config;
use harw_session_host::{
    AssistantAdmission, AssistantNotebookWitness, AssistantOutreachProvider, HostError,
    SessionHost,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::UNTIL_REVOKED,
};
use harw_types::{ContentDigest, DeviceId};
use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use serde::Serialize;
use zeroize::Zeroizing;

use crate::{
    personal_uia_grant::{Target, require_delegate_owner},
    personal_uia_memory::{
        PERSONA_DISCLOSURE_SLOT, RecallDirectory, installed_persona_base, outreach_offers,
    },
    personal_uia_persona::{
        disclosure_digest, learning::may_remember, peek, with_current_snapshot,
    },
    personal_uia_policy,
    personal_uia_provision::{STORE, open_private},
    personal_uia_workbench::setup::{Source, identity},
};

use super::{
    Outbox, State, Suppression, Transaction, authority, digest, invalid, owner,
    policy::{AllowedTopic, Effect, Opening, Topic, Update, clock, minutes},
    reflection::{self, LookBackChange, LookBackChoice, LookBackStanding, LookBackState},
    storage,
};
pub(crate) use contact::install_contact;
use grant::ContactAccess;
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

/// A right or a source that is no longer there.
fn gone(error: &HostError) -> bool {
    matches!(
        error,
        HostError::Revoked | HostError::NotFound | HostError::Denied(_)
    )
}

/// None if a check did not hold or its source is unusable. A locked source
/// decides nothing and stays an error.
fn unless_busy<T>(checked: Result<T, HostError>) -> Result<Option<T>, HostError> {
    match checked {
        Ok(value) => Ok(Some(value)),
        Err(HostError::Busy(reason)) => Err(HostError::Busy(reason)),
        Err(_) => Ok(None),
    }
}

/// One topic whose outreach right stands for exactly this device now.
#[derive(Clone)]
struct Offer {
    topic: Topic,
    until: Timestamp,
    /// Covers every revision that allows the topic. None while the Persona or
    /// its disclosure does not allow an own message.
    evidence: Option<ContentDigest>,
}

/// The model that gets the look back.
#[derive(Clone)]
struct LookBackModel {
    provider: String,
    model: String,
    destination: ContentDigest,
    /// The main conversation may be remembered and learned from.
    allowed: bool,
}

/// What a change of the topics rests on outside of the policy. Each part is
/// read only when it is needed, so a withdrawal needs none of them.
trait Grounds {
    fn offers(&self) -> Result<Vec<Offer>, HostError>;
    fn look_back(&self) -> Result<LookBackStanding, HostError>;
    fn model(&self) -> Result<LookBackModel, HostError>;
}

/// The live state. The host already holds the device grant, the catalog and the
/// epoch, so nothing here may take one of them again.
struct Mounted<'a> {
    visit: &'a Visit<'a>,
    target: Target,
}

impl Mounted<'_> {
    /// Every check of the local command that does not depend on the topic.
    fn persona(&self, processor: &str) -> Result<(ContentDigest, Timestamp), HostError> {
        let Visit {
            source,
            record,
            member,
            revision,
            expires_at,
        } = *self.visit;
        let route = record.model_route.as_ref().ok_or(HostError::Revoked)?;
        let (base, config) = installed_persona_base(&source.home, &self.target, record)?;
        let current = processor_route_for_config(
            &config,
            &route.provider,
            &route.model,
            record.config_revision,
        )
        .map_err(|_| HostError::Revoked)?;
        if current != processor {
            return Err(HostError::Revoked);
        }
        let directory: &File = &source.directory;
        let persona = peek(directory, record)?;
        let projection = base
            .with_owner_overrides(&persona.fields)
            .map_err(|_| HostError::Revoked)?;
        if projection.fields().initiative == Some(harw_agent_dsl::persona::Initiative::Reactive) {
            return Err(HostError::Revoked);
        }
        let projected = projection.digest().map_err(|_| HostError::Revoked)?;
        let disclosed = disclosure_digest(persona.revision, projected);
        let disclosures =
            RecallDirectory::new(self.target.instance_dir(), Arc::new(directory.try_clone()?));
        with_current_snapshot(directory, record, &persona, || {
            let mut found = None;
            disclosures.with_current_disclosure(
                &member.device,
                PERSONA_DISCLOSURE_SLOT,
                |grant| {
                    let now = Timestamp::now();
                    if grant.fact_digest != disclosed
                        || !grant.permits(record, member, revision, expires_at, processor, now)
                    {
                        return Err(HostError::Revoked);
                    }
                    let proof = digest(&(
                        "harw.personal-uia.contact.persona-evidence/v1",
                        authority::catalog_digest(record)?,
                        processor,
                        persona.revision,
                        projected,
                        grant.revision,
                    ))?;
                    found = Some((proof, grant.expires_at));
                    Ok(())
                },
            )?;
            found.ok_or(HostError::Revoked)
        })
    }
}

impl Grounds for Mounted<'_> {
    fn offers(&self) -> Result<Vec<Offer>, HostError> {
        let visit = self.visit;
        let send = (visit.revision, visit.expires_at);
        let directory: &File = &visit.source.directory;
        // A locked store says nothing about the topics.
        let (processor, rows) = match outreach_offers(
            &visit.source.home,
            &self.target,
            directory,
            visit.record,
            send,
        ) {
            Ok(found) => found,
            Err(error) if gone(&error) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        // Without a usable Persona no topic can be allowed, but the device still
        // sees and withdraws what it allowed before.
        let persona = unless_busy(self.persona(&processor))?;
        rows.into_iter()
            .map(|row| {
                let evidence = persona
                    .map(|(proof, _)| {
                        digest(&(
                            "harw.personal-uia.contact.topic-evidence/v1",
                            proof,
                            &row.space,
                            &row.fact,
                            row.revision,
                            row.digest,
                            row.grant_revision,
                        ))
                    })
                    .transpose()?;
                Ok(Offer {
                    until: persona.map_or(row.until, |(_, end)| row.until.min(end)),
                    topic: Topic {
                        space: row.space,
                        fact: row.fact,
                    },
                    evidence,
                })
            })
            .collect()
    }

    fn look_back(&self) -> Result<LookBackStanding, HostError> {
        let visit = self.visit;
        reflection::look_back_standing(&visit.source.directory, visit.record, visit.member)
    }

    fn model(&self) -> Result<LookBackModel, HostError> {
        let Visit { source, record, .. } = *self.visit;
        let directory: &File = &source.directory;
        let route = self
            .target
            .look_back_route(&source.home, directory, record)?;
        let catalog = PersonalUiaCatalog::from_directory(open_private(
            &source.remote.join(STORE).join("catalog"),
        )?)?;
        if catalog.read(&record.instance)?.as_ref() != Some(record) {
            return Err(HostError::Revoked);
        }
        Ok(LookBackModel {
            allowed: may_remember(directory, &record.canonical_session)
                && personal_uia_policy::current(&catalog, record).captures_memory(),
            provider: route.provider,
            model: route.model,
            destination: route.destination,
        })
    }
}

/// The answer to one action about topics, and the change of the look back that
/// belongs to it. Nothing is saved yet.
struct Decided<'a> {
    result: AssistantContactResult,
    look_back: Option<reflection::Pending<'a>>,
}

impl Visit<'_> {
    /// The mounted gateway proved its own key, and the host holds the guards.
    fn mounted(&self) -> Result<Mounted<'_>, HostError> {
        let source = self.source;
        let target = Target::open_mounted(&source.home, &self.member.device, &source.instance)
            .map_err(HostError::Storage)?;
        if target.record() != self.record
            || target.member() != self.member
            || target.profile_name() != source.profile
        {
            return Err(HostError::Revoked);
        }
        authority::require_owner(&target)?;
        let send = target.current_send_grant()?;
        if send.revision != self.revision || send.expires_at != self.expires_at {
            return Err(HostError::Revoked);
        }
        Ok(Mounted {
            visit: self,
            target,
        })
    }

    /// Show the topics of this device and the look back, or change one of them.
    fn topics(
        &self,
        store: &mut Outbox,
        slot: usize,
        action: &AssistantContactAction,
        now: Timestamp,
        until: &mut Timestamp,
    ) -> Result<Decided<'_>, HostError> {
        let grounds = self.mounted()?;
        let own = (&self.member.device, owner(self.record, self.member)?);
        let (result, change) = decide(&grounds, own, store, slot, action, now, until)?;
        let look_back = change
            .map(|change| {
                let directory: &File = &self.source.directory;
                reflection::prepare(directory, self.record, self.member, change)
            })
            .transpose()?;
        Ok(Decided { result, look_back })
    }
}

/// Save one applied change. The caller still holds both journals. If only one
/// of them can be written, the look back stays off or is switched off, and the
/// device learns that the change is not confirmed.
fn save_applied(
    store: &Transaction<'_, Outbox>,
    look_back: Option<&reflection::Pending<'_>>,
    now: Timestamp,
    until: Timestamp,
    live: &dyn Fn() -> bool,
) -> Result<(), HostError> {
    match look_back {
        None => store.save_guarded(now, until, live),
        Some(pending) if pending.enables() => {
            store.save_guarded(now, until, live)?;
            pending.save(now, until, live)
        }
        Some(pending) => {
            pending.save(now, until, live)?;
            store.save_guarded(now, until, live)
        }
    }
}

/// A resolved change of the topics or of the look back.
enum Step {
    Topic(Update),
    LookBack(LookBackChange),
}

/// What the policy makes of a change before its review.
enum Resolved {
    Protected,
    Unchanged,
    Step {
        step: Step,
        raises: bool,
        /// The review holds only for exactly this state.
        evidence: ContentDigest,
    },
}

fn decide(
    grounds: &impl Grounds,
    own: (&DeviceId, ContentDigest),
    store: &mut Outbox,
    slot: usize,
    action: &AssistantContactAction,
    now: Timestamp,
    until: &mut Timestamp,
) -> Result<(AssistantContactResult, Option<LookBackChange>), HostError> {
    use AssistantContactResult as Outcome;
    let share = store.sharing.get(slot).ok_or(HostError::Revoked)?;
    let access = share.contact.ok_or(HostError::Revoked)?;
    let may_raise = share.writable && access == ContactAccess::Raise;
    let (expected, change) = match action {
        AssistantContactAction::Topics { after } => {
            let topics = listed(grounds, own, store, share, after.as_deref(), now, until)?;
            let topics = Box::new(topics);
            return Ok((Outcome::Topics { topics }, None));
        }
        AssistantContactAction::PreviewTopics { expected, change }
        | AssistantContactAction::ApplyTopics {
            expected, change, ..
        } => (*expected, change),
        _ => return Err(HostError::Revoked),
    };
    if !share.writable {
        return Ok((Outcome::Protected, None));
    }
    if expected != store.revision {
        return Ok((Outcome::Conflict, None));
    }
    let resolved = resolve(grounds, own, store, share, change, may_raise, now, until)?;
    let (step, raises, evidence) = match resolved {
        Resolved::Protected => return Ok((Outcome::Protected, None)),
        Resolved::Unchanged if matches!(action, AssistantContactAction::PreviewTopics { .. }) => {
            return Ok((Outcome::Protected, None));
        }
        Resolved::Unchanged => return Ok((Outcome::Unchanged, None)),
        Resolved::Step {
            step,
            raises,
            evidence,
        } => (step, raises, evidence),
    };
    let AssistantContactAction::ApplyTopics {
        review,
        review_until,
        ..
    } = action
    else {
        let result = Outcome::Review {
            review: share.topics_review(expected, change, evidence, *until)?,
            review_until: *until,
            raises,
        };
        return Ok((result, None));
    };
    if *review_until <= now
        || *review_until > *until
        || *review != share.topics_review(expected, change, evidence, *review_until)?
    {
        return Ok((Outcome::Protected, None));
    }
    *until = *review_until;
    let (withdrawn, look_back) = match step {
        Step::Topic(update) => (Some(store.change(update)?), None),
        // The policy revision also orders the changes of the look back.
        Step::LookBack(change) => {
            store.advance()?;
            (None, Some(change))
        }
    };
    let result = Outcome::Applied {
        revision: store.revision,
        withdrawn,
    };
    Ok((result, look_back))
}

#[allow(clippy::too_many_arguments)] // Each value has its own check.
fn resolve(
    grounds: &impl Grounds,
    (device, owner): (&DeviceId, ContentDigest),
    store: &Outbox,
    share: &Share,
    change: &AssistantContactTopicsChange,
    may_raise: bool,
    now: Timestamp,
    until: &mut Timestamp,
) -> Result<Resolved, HostError> {
    match change {
        AssistantContactTopicsChange::Allow { topic } => {
            if !may_raise {
                return Ok(Resolved::Protected);
            }
            let mut found = None;
            for offer in grounds.offers()? {
                if share.topic(offer.topic.key()?) == *topic {
                    found = Some(offer);
                }
            }
            let Some(Offer {
                topic,
                until: end,
                evidence: Some(evidence),
            }) = found.filter(|offer| now < offer.until)
            else {
                return Ok(Resolved::Protected);
            };
            let update = Update::Allow(AllowedTopic {
                topic,
                device: device.clone(),
                owner,
            });
            let raises = match store.effect(&update) {
                Effect::Refused => return Ok(Resolved::Protected),
                Effect::Unchanged => return Ok(Resolved::Unchanged),
                Effect::Reduces => false,
                Effect::Raises => true,
            };
            *until = (*until).min(end);
            Ok(Resolved::Step {
                step: Step::Topic(update),
                raises,
                evidence,
            })
        }
        AssistantContactTopicsChange::Withdraw { topic } => {
            for row in own_rows(store, device, owner) {
                if share.topic(row.topic.key()?) == *topic {
                    return Ok(Resolved::Step {
                        step: Step::Topic(Update::Disallow(row.topic.clone())),
                        raises: false,
                        evidence: ContentDigest::of(b"withdraw"),
                    });
                }
            }
            Ok(Resolved::Protected)
        }
        AssistantContactTopicsChange::SetLookBack { setting } => {
            let standing = grounds.look_back()?;
            let next = match (&standing.state, setting) {
                (LookBackState::OtherDevice, _) => return Ok(Resolved::Protected),
                (LookBackState::Off, None) => return Ok(Resolved::Unchanged),
                (LookBackState::On { .. }, None) => None,
                (state, Some(setting)) => {
                    let Some(choice) = choice(setting).filter(|_| may_raise) else {
                        return Ok(Resolved::Protected);
                    };
                    let model = match grounds.model() {
                        Ok(model) if model.allowed => model,
                        Ok(_) => return Ok(Resolved::Protected),
                        Err(error) if gone(&error) => return Ok(Resolved::Protected),
                        Err(error) => return Err(error),
                    };
                    if let LookBackState::On {
                        choice: old,
                        destination,
                        complete: true,
                    } = state
                        && shown(old) == *setting
                        && *destination == model.destination
                    {
                        return Ok(Resolved::Unchanged);
                    }
                    Some((choice, model.destination))
                }
            };
            Ok(Resolved::Step {
                raises: next.is_some(),
                evidence: digest(&(
                    "harw.personal-uia.contact.look-back-evidence/v1",
                    standing.proof,
                    next.as_ref().map(|(_, destination)| destination),
                ))?,
                step: Step::LookBack(LookBackChange {
                    proof: standing.proof,
                    next,
                    at: now,
                }),
            })
        }
    }
}

/// Rows that this device allowed. Those of another one are never named.
fn own_rows<'a>(
    store: &'a Outbox,
    device: &'a DeviceId,
    owner: ContentDigest,
) -> impl Iterator<Item = &'a AllowedTopic> {
    store
        .standing
        .iter()
        .flat_map(|standing| &standing.topics)
        .filter(move |row| row.device == *device && row.owner == owner)
}

/// The ledger keeps only shorter zone names than the wire can carry.
fn choice(setting: &AssistantContactLookBackSetting) -> Option<LookBackChoice> {
    if setting.time_zone.len() > 64 || TimeZone::get(&setting.time_zone).is_err() {
        return None;
    }
    Some(LookBackChoice {
        from: clock(setting.from_minute).ok()?,
        zone: setting.time_zone.clone(),
        topics: setting.with_topics,
    })
}

fn shown(choice: &LookBackChoice) -> AssistantContactLookBackSetting {
    AssistantContactLookBackSetting {
        from_minute: minutes(choice.from),
        time_zone: choice.zone.clone(),
        with_topics: choice.topics,
    }
}

fn listed(
    grounds: &impl Grounds,
    (device, owner): (&DeviceId, ContentDigest),
    store: &Outbox,
    share: &Share,
    after: Option<&str>,
    now: Timestamp,
    until: &mut Timestamp,
) -> Result<AssistantContactTopics, HostError> {
    let may_raise = share.writable && share.contact == Some(ContactAccess::Raise);
    let offers = grounds.offers()?;
    let mut rows = BTreeMap::new();
    for row in own_rows(store, device, owner) {
        let key = row.topic.key()?;
        let offer = AssistantContactOffer {
            id: share.topic(key),
            label: None,
            allowed: true,
            muted: store.muted.contains(&key),
            can_allow: false,
            can_withdraw: share.writable,
        };
        rows.insert(offer.id.clone(), (offer, None));
    }
    for offer in offers.iter().filter(|offer| now < offer.until) {
        let key = offer.topic.key()?;
        let id = share.topic(key);
        let same_name = offers
            .iter()
            .filter(|other| other.topic.fact == offer.topic.fact)
            .count();
        let label = if same_name > 1 {
            format!("{} ({})", offer.topic.fact, offer.topic.space)
        } else {
            offer.topic.fact.clone()
        };
        let update = Update::Allow(AllowedTopic {
            topic: offer.topic.clone(),
            device: device.clone(),
            owner,
        });
        let (row, end) = rows.entry(id.clone()).or_insert_with(|| {
            let new = AssistantContactOffer {
                id,
                label: None,
                allowed: false,
                muted: store.muted.contains(&key),
                can_allow: may_raise
                    && offer.evidence.is_some()
                    && store.effect(&update) == Effect::Raises,
                can_withdraw: false,
            };
            (new, None)
        });
        row.label = Some(label);
        *end = Some(offer.until);
    }
    let mut page: Vec<_> = rows
        .into_iter()
        .filter(|(id, _)| after.is_none_or(|after| id.as_str() > after))
        .map(|(_, row)| row)
        .collect();
    let more = page.len() > ASSISTANT_CONTACT_OFFERS;
    page.truncate(ASSISTANT_CONTACT_OFFERS);
    let next = page
        .last()
        .filter(|_| more)
        .map(|(offer, _)| offer.id.clone());
    for end in page.iter().filter_map(|(_, end)| *end) {
        *until = (*until).min(end);
    }
    Ok(AssistantContactTopics {
        offers: page.into_iter().map(|(offer, _)| offer).collect(),
        look_back: look_back(grounds, may_raise),
        next,
    })
}

/// Anything unreadable is unknown and never off.
fn look_back(grounds: &impl Grounds, may_raise: bool) -> AssistantContactLookBack {
    let Ok(standing) = grounds.look_back() else {
        return AssistantContactLookBack::Unknown;
    };
    let name = |text: &String| {
        harw_knowledge::workbench::assistant::valid_text(text, 256, false) && text.trim() == text
    };
    let model = || {
        grounds
            .model()
            .ok()
            .filter(|row| name(&row.provider) && name(&row.model))
    };
    match standing.state {
        LookBackState::OtherDevice => AssistantContactLookBack::OtherDevice,
        LookBackState::Off => {
            let model = model();
            AssistantContactLookBack::Off {
                can_enable: may_raise && model.as_ref().is_some_and(|row| row.allowed),
                provider: model.as_ref().map(|row| row.provider.clone()),
                model: model.map(|row| row.model),
            }
        }
        // Another model than the approved one gets nothing and is not named.
        LookBackState::On {
            choice,
            destination,
            ..
        } => {
            let model = model().filter(|row| row.destination == destination);
            AssistantContactLookBack::On {
                setting: shown(&choice),
                provider: model.as_ref().map(|row| row.provider.clone()),
                model: model.map(|row| row.model),
            }
        }
    }
}

impl Share {
    fn topics_review(
        &self,
        expected: u64,
        change: &AssistantContactTopicsChange,
        evidence: ContentDigest,
        until: Timestamp,
    ) -> Result<String, HostError> {
        let bytes = serde_json::to_vec(&(
            "harw.personal-uia.contact.topics-review/v1",
            self.binding,
            self.revision,
            self.expires_at,
            expected,
            change,
            evidence,
            until,
        ))
        .map_err(|_| invalid())?;
        Ok(blake3::keyed_hash(&self.key, &bytes).to_hex().to_string())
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

#[cfg(test)]
mod topic_tests {
    use serde_json::json;

    use super::super::{
        policy::Rule,
        tests::{approved, timing},
    };
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    type Answer = (AssistantContactResult, Option<LookBackChange>);

    /// Stands in for the memory, the ledger and the model.
    struct Fixed {
        /// None means that the store is locked.
        offers: Option<Vec<Offer>>,
        look_back: Option<LookBackState>,
        allowed: bool,
    }

    impl Fixed {
        fn new(facts: &[&str]) -> TestResult<Self> {
            let offers = facts
                .iter()
                .map(|fact| {
                    Ok(Offer {
                        topic: approved(fact, now()?)?.topic,
                        until: now()?.checked_add(SignedDuration::from_hours(1))?,
                        evidence: Some(ContentDigest::of(fact.as_bytes())),
                    })
                })
                .collect::<TestResult<Vec<_>>>()?;
            Ok(Self {
                offers: Some(offers),
                look_back: Some(LookBackState::Off),
                allowed: true,
            })
        }
    }

    impl Grounds for Fixed {
        fn offers(&self) -> Result<Vec<Offer>, HostError> {
            self.offers
                .clone()
                .ok_or_else(|| HostError::Busy("locked".into()))
        }

        fn look_back(&self) -> Result<LookBackStanding, HostError> {
            let state = self.look_back.clone().ok_or_else(invalid)?;
            let proof = match &state {
                LookBackState::Off => "off",
                LookBackState::On { .. } => "on",
                LookBackState::OtherDevice => "other",
            };
            Ok(LookBackStanding {
                state,
                proof: ContentDigest::of(proof.as_bytes()),
            })
        }

        fn model(&self) -> Result<LookBackModel, HostError> {
            Ok(LookBackModel {
                provider: "local".into(),
                model: "small".into(),
                destination: ContentDigest::of(b"destination"),
                allowed: self.allowed,
            })
        }
    }

    fn now() -> TestResult<Timestamp> {
        Ok("2026-05-01T10:00:00Z".parse()?)
    }

    fn share(device: &str, key: u8, contact: ContactAccess, writable: bool) -> TestResult<Share> {
        Ok(serde_json::from_value(json!({
            "device": device, "binding": ContentDigest::of(device.as_bytes()),
            "expires_at": Timestamp::MAX, "revision": key, "writable": writable,
            "can_watch": false, "watching": false, "key": vec![key; 32], "contact": contact,
        }))?)
    }

    /// The first device may raise contact, the second may reduce it and the
    /// third may only read.
    fn store() -> TestResult<Outbox> {
        Ok(Outbox {
            sharing: vec![
                share("device", 1, ContactAccess::Raise, true)?,
                share("tablet", 2, ContactAccess::View, true)?,
                share("watch", 3, ContactAccess::View, false)?,
            ],
            ..Outbox::default()
        })
    }

    fn ask(
        grounds: &Fixed,
        store: &mut Outbox,
        slot: usize,
        action: &AssistantContactAction,
        now: Timestamp,
    ) -> TestResult<Answer> {
        let mut until = now.checked_add(SignedDuration::from_secs(90))?;
        let device = store.sharing[slot].device.clone();
        let own = (&device, ContentDigest::of(b"owner"));
        let answer = decide(grounds, own, store, slot, action, now, &mut until)?;
        Ok(answer)
    }

    fn page(
        grounds: &Fixed,
        store: &mut Outbox,
        slot: usize,
    ) -> TestResult<AssistantContactTopics> {
        let action = AssistantContactAction::Topics { after: None };
        match ask(grounds, store, slot, &action, now()?)?.0 {
            AssistantContactResult::Topics { topics } => Ok(*topics),
            _ => Err("missing topics".into()),
        }
    }

    fn preview(
        grounds: &Fixed,
        store: &mut Outbox,
        slot: usize,
        change: &AssistantContactTopicsChange,
    ) -> TestResult<AssistantContactResult> {
        let action = AssistantContactAction::PreviewTopics {
            expected: store.revision,
            change: change.clone(),
        };
        Ok(ask(grounds, store, slot, &action, now()?)?.0)
    }

    /// The confirmation of a preview by the first device.
    fn reviewed(
        grounds: &Fixed,
        store: &mut Outbox,
        change: &AssistantContactTopicsChange,
        expect_raise: bool,
    ) -> TestResult<AssistantContactAction> {
        let AssistantContactResult::Review {
            review,
            review_until,
            raises,
        } = preview(grounds, store, 0, change)?
        else {
            return Err("missing review".into());
        };
        assert_eq!(raises, expect_raise);
        Ok(AssistantContactAction::ApplyTopics {
            expected: store.revision,
            change: change.clone(),
            review,
            review_until,
        })
    }

    fn protected(result: &AssistantContactResult) -> bool {
        *result == AssistantContactResult::Protected
    }

    #[test]
    fn a_topic_is_allowed_once_after_its_own_review() -> TestResult {
        let grounds = Fixed::new(&["garden", "guitar"])?;
        let mut store = store()?;
        let shown = page(&grounds, &mut store, 0)?;
        assert_eq!(shown.offers.len(), 2);
        assert!(shown.offers.iter().all(|row| row.can_allow && !row.allowed));
        let id = |name: &str| {
            shown
                .offers
                .iter()
                .find(|row| row.label.as_deref() == Some(name))
                .map(|row| row.id.clone())
                .ok_or("missing topic")
        };
        let allow = AssistantContactTopicsChange::Allow {
            topic: id("garden")?,
        };
        let apply = reviewed(&grounds, &mut store, &allow, true)?;
        let AssistantContactAction::ApplyTopics {
            expected,
            review,
            review_until,
            ..
        } = apply.clone()
        else {
            return Err("missing confirmation".into());
        };

        // The review names exactly this change, end, revision and state.
        let other = AssistantContactAction::ApplyTopics {
            expected,
            change: AssistantContactTopicsChange::Allow {
                topic: id("guitar")?,
            },
            review: review.clone(),
            review_until,
        };
        assert!(protected(&ask(&grounds, &mut store, 0, &other, now()?)?.0));
        let late = ask(&grounds, &mut store, 0, &apply, review_until)?.0;
        assert!(protected(&late));
        let mut edited = Fixed::new(&["garden"])?;
        for offer in edited.offers.iter_mut().flatten() {
            offer.evidence = Some(ContentDigest::of(b"a newer text"));
        }
        assert!(protected(&ask(&edited, &mut store, 0, &apply, now()?)?.0));
        let wrong = AssistantContactAction::ApplyTopics {
            expected: expected + 1,
            change: allow.clone(),
            review,
            review_until,
        };
        assert!(
            ask(&grounds, &mut store, 0, &wrong, now()?)?.0 == AssistantContactResult::Conflict
        );
        assert_eq!(store.revision, expected);

        let applied = AssistantContactResult::Applied {
            revision: expected + 1,
            withdrawn: Some(0),
        };
        assert!(ask(&grounds, &mut store, 0, &apply, now()?)?.0 == applied);
        assert_eq!(store.revision, expected + 1);
        assert!(
            ask(&grounds, &mut store, 0, &apply, now()?)?.0 == AssistantContactResult::Conflict
        );
        assert_eq!(store.revision, expected + 1);
        // Allowing a topic turns nothing on.
        assert_eq!(store.mode(), Outbox::default().mode());
        let shown = page(&grounds, &mut store, 0)?;
        let row = shown.offers.iter().find(|row| row.allowed);
        assert!(row.is_some_and(|row| row.can_withdraw && !row.can_allow));
        Ok(())
    }

    #[test]
    fn a_narrower_release_sees_the_topics_but_allows_none() -> TestResult {
        let mut grounds = Fixed::new(&["garden"])?;
        let mut store = store()?;
        for slot in [1, 2] {
            let shown = page(&grounds, &mut store, slot)?;
            let [offer] = shown.offers.as_slice() else {
                return Err("one topic expected".into());
            };
            assert!(offer.label.is_some() && !offer.can_allow && !offer.can_withdraw);
            assert!(matches!(
                shown.look_back,
                AssistantContactLookBack::Off {
                    can_enable: false,
                    ..
                }
            ));
            let allow = AssistantContactTopicsChange::Allow {
                topic: offer.id.clone(),
            };
            assert!(protected(&preview(&grounds, &mut store, slot, &allow)?));
            let enable = look_back_at(1260);
            assert!(protected(&preview(&grounds, &mut store, slot, &enable)?));
        }
        // A share from before the contact policy shows nothing at all.
        store.sharing[0].contact = None;
        assert!(page(&grounds, &mut store, 0).is_err());
        // A locked memory is never an empty list.
        grounds.offers = None;
        assert!(page(&grounds, &mut store, 1).is_err());
        Ok(())
    }

    #[test]
    fn only_own_rows_are_listed_and_withdrawn_also_without_their_source() -> TestResult {
        let grounds = Fixed::new(&["garden"])?;
        let mut store = store()?;
        let authorization = approved("garden", now()?)?;
        let row = AllowedTopic {
            topic: authorization.topic.clone(),
            device: "tablet".try_into()?,
            owner: authorization.owner,
        };
        store.allow(row.clone())?;
        store.advance()?;
        // The topic stands for this device too, but the row belongs elsewhere.
        let shown = page(&grounds, &mut store, 0)?;
        let [offer] = shown.offers.as_slice() else {
            return Err("one topic expected".into());
        };
        assert!(!offer.allowed && !offer.can_allow && !offer.can_withdraw);
        let topic = offer.id.clone();
        for change in [
            AssistantContactTopicsChange::Allow {
                topic: topic.clone(),
            },
            AssistantContactTopicsChange::Withdraw {
                topic: topic.clone(),
            },
        ] {
            assert!(protected(&preview(&grounds, &mut store, 0, &change)?));
        }
        let gone = Fixed::new(&[])?;
        assert!(page(&gone, &mut store, 0)?.offers.is_empty());

        store.allow(AllowedTopic {
            device: authorization.device.clone(),
            ..row
        })?;
        store.advance()?;
        store.issue(authorization, timing(now()?)?, now()?)?;
        store.events[0].rule = Some(Rule::Personal);
        let shown = page(&gone, &mut store, 0)?;
        assert!(shown.offers.len() == 1 && shown.offers[0].label.is_none());
        let mut locked = Fixed::new(&[])?;
        locked.offers = None;
        let withdraw = AssistantContactTopicsChange::Withdraw { topic };
        let apply = reviewed(&locked, &mut store, &withdraw, false)?;
        let revision = store.revision;
        let applied = AssistantContactResult::Applied {
            revision: revision + 1,
            withdrawn: Some(1),
        };
        assert!(ask(&locked, &mut store, 0, &apply, now()?)?.0 == applied);
        assert!(page(&gone, &mut store, 0)?.offers.is_empty());
        Ok(())
    }

    #[test]
    fn an_unusable_persona_only_keeps_topics_from_being_allowed() -> TestResult {
        assert!(matches!(unless_busy(Ok(1)), Ok(Some(1))));
        for error in [
            HostError::Storage("older journal".into()),
            HostError::Revoked,
            HostError::Denied("no right".into()),
        ] {
            assert!(matches!(unless_busy::<()>(Err(error)), Ok(None)));
        }
        let locked = unless_busy::<()>(Err(HostError::Busy("locked".into())));
        assert!(matches!(locked, Err(HostError::Busy(_))));

        let mut grounds = Fixed::new(&["garden", "guitar"])?;
        for offer in grounds.offers.iter_mut().flatten() {
            offer.evidence = None;
        }
        grounds.look_back = Some(running()?);
        let mut store = store()?;
        let authorization = approved("garden", now()?)?;
        store.allow(AllowedTopic {
            topic: authorization.topic,
            device: "device".try_into()?,
            owner: ContentDigest::of(b"owner"),
        })?;
        store.advance()?;
        let shown = page(&grounds, &mut store, 0)?;
        assert!(shown.offers.len() == 2 && shown.offers.iter().all(|row| !row.can_allow));
        assert!(matches!(
            shown.look_back,
            AssistantContactLookBack::On { .. }
        ));
        for AssistantContactOffer {
            id: topic, allowed, ..
        } in shown.offers
        {
            let change = if allowed {
                AssistantContactTopicsChange::Withdraw { topic }
            } else {
                AssistantContactTopicsChange::Allow { topic }
            };
            let result = preview(&grounds, &mut store, 0, &change)?;
            assert_eq!(protected(&result), !allowed);
        }
        Ok(())
    }

    fn look_back_at(from_minute: u16) -> AssistantContactTopicsChange {
        AssistantContactTopicsChange::SetLookBack {
            setting: Some(AssistantContactLookBackSetting {
                from_minute,
                time_zone: "Europe/Berlin".into(),
                with_topics: false,
            }),
        }
    }

    fn running() -> TestResult<LookBackState> {
        Ok(LookBackState::On {
            choice: LookBackChoice {
                from: clock(1260)?,
                zone: "Europe/Berlin".into(),
                topics: false,
            },
            destination: ContentDigest::of(b"destination"),
            complete: true,
        })
    }

    #[test]
    fn the_look_back_is_switched_with_one_policy_revision() -> TestResult {
        let mut grounds = Fixed::new(&[])?;
        let mut store = store()?;
        let enable = look_back_at(1260);
        let off = AssistantContactTopicsChange::SetLookBack { setting: None };
        let apply = reviewed(&grounds, &mut store, &enable, true)?;
        let revision = store.revision;
        let (result, change) = ask(&grounds, &mut store, 0, &apply, now()?)?;
        let applied = |revision| AssistantContactResult::Applied {
            revision,
            withdrawn: None,
        };
        assert!(result == applied(revision + 1) && store.revision == revision + 1);
        let change = change.ok_or("missing change")?;
        assert!(change.proof == ContentDigest::of(b"off") && change.next.is_some());
        let (again, change) = ask(&grounds, &mut store, 0, &apply, now()?)?;
        assert!(again == AssistantContactResult::Conflict && change.is_none());

        // An approval that changed since the preview needs a new review.
        let apply = reviewed(&grounds, &mut store, &look_back_at(60), true)?;
        grounds.look_back = Some(running()?);
        assert!(protected(&ask(&grounds, &mut store, 0, &apply, now()?)?.0));
        assert!(protected(&preview(&grounds, &mut store, 0, &enable)?));
        assert!(matches!(
            page(&grounds, &mut store, 0)?.look_back,
            AssistantContactLookBack::On { setting, model: Some(_), .. }
                if setting.from_minute == 1260
        ));

        let apply = reviewed(&grounds, &mut store, &off, false)?;
        let revision = store.revision;
        let (result, change) = ask(&grounds, &mut store, 0, &apply, now()?)?;
        assert!(result == applied(revision + 1));
        assert!(change.is_some_and(|change| change.next.is_none()));
        Ok(())
    }

    #[test]
    fn a_look_back_of_another_device_or_without_memory_stays() -> TestResult {
        let mut grounds = Fixed::new(&[])?;
        let mut store = store()?;
        let off = AssistantContactTopicsChange::SetLookBack { setting: None };
        grounds.allowed = false;
        assert!(protected(&preview(
            &grounds,
            &mut store,
            0,
            &look_back_at(1260)
        )?));
        grounds.allowed = true;
        grounds.look_back = Some(LookBackState::OtherDevice);
        assert!(page(&grounds, &mut store, 0)?.look_back == AssistantContactLookBack::OtherDevice);
        for change in [look_back_at(1260), off] {
            assert!(protected(&preview(&grounds, &mut store, 0, &change)?));
        }
        grounds.look_back = None;
        assert!(page(&grounds, &mut store, 0)?.look_back == AssistantContactLookBack::Unknown);
        Ok(())
    }

    #[test]
    fn a_long_list_continues_after_its_last_topic() -> TestResult {
        let names: Vec<String> = (0..=ASSISTANT_CONTACT_OFFERS)
            .map(|index| format!("topic-{index}"))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let grounds = Fixed::new(&names)?;
        let mut store = store()?;
        let first = page(&grounds, &mut store, 0)?;
        assert_eq!(first.offers.len(), ASSISTANT_CONTACT_OFFERS);
        let action = AssistantContactAction::Topics { after: first.next };
        let AssistantContactResult::Topics { topics } =
            ask(&grounds, &mut store, 0, &action, now()?)?.0
        else {
            return Err("missing page".into());
        };
        assert!(topics.offers.len() == 1 && topics.next.is_none());
        assert!(!first.offers.contains(&topics.offers[0]));
        Ok(())
    }
}
