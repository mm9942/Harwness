//! The gateway's existing supervised event wake calls this synchronous lane.
//! One bounded attempt per instance. The worker lock survives model I/O, but
//! no writer, source, policy, roster, catalog or epoch guard does.
//!
//! The owner's assistant policy only holds an opening back. It never suppresses
//! a queued one, and an interrupted publication is reconciled in any case.
//!
//! Optional security messages have their own lane, [`security_tick`], which
//! needs no opening and never touches a mandatory alert. It calls a model only
//! for an assessment that the owner granted, after every message of the pass.

use std::{
    cell::OnceCell,
    fs::File,
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use harw_config::UiLanguage;
use harw_fsutil::open_dir_at;
use harw_local_host::build_personal_uia_composer;
use harw_ops::proactive::{ContactCandidate, ContactDecision};
use harw_protocol::{
    dod::{ExportSource, ReadState as SourceState, Snapshot, SnapshotRequest},
    uia::{AssistantBackgroundMode, AssistantInstanceRef, AssistantNoticeKind},
};
use harw_runtime::{
    ModelSource, SecretResolver, dod_watch::DodOwnerHandle,
    personal_persona::PersonalPersonaOverrides,
};
use harw_session_host::{
    AssistantInteractionCheck, AssistantInteractionHorizon, HostError, SessionHost,
    dod_read::DodReadOptions,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use harw_types::{ContentDigest, ItemId};
use jiff::{SignedDuration, Timestamp};
use zeroize::Zeroizing;

use crate::{
    personal_uia_defense::{AssignedReader, AssignedSource, Following, Working},
    personal_uia_grant::Target,
    personal_uia_persona::learning::may_remember,
    personal_uia_policy::{
        self, Bound, Budget, Decision, Demand, EffectivePolicy, Expiry, Refusal, Usage, Want,
    },
    personal_uia_provision::{STORE, open_private},
    personal_uia_recall::ProcessorRoutePolicy,
    personal_uia_workbench::{
        Investigator, Recorded, Refused,
        setup::{Source, identity},
        with_recorded,
    },
    session_serve_remote::personal_uia::load_profile,
};

use super::{
    authority::{self, Evidence, SecurityWriter},
    inbox::{ReadState, Reminder, Reminders, canonical_texts},
    kinds::{self, Grounds, Support, Talk},
    notices::{self, SecurityNotice, SecurityNotices},
    owner,
    policy::{
        AllowedTopic, Authorization, Basis, CONVERSATION_GAP, Opening, Outbox, OutreachKind, State,
        Suppression, Topic,
    },
    storage::{self, Transaction},
};

/// Reserved wall time of one opening.
const OPENING_WALL_SECS: u64 = 45;
/// Limit of one published opening, source line included.
const MAX_MESSAGE_BYTES: usize = 1024;
/// Without a retention of the owner, older talk is not told to the model.
const DEFAULT_TALK_DAYS: u16 = 30;

pub(crate) fn tick(
    home: &Path,
    host: &SessionHost,
    remote_dir: &Path,
    instances: &[AssistantInstanceRef],
) -> Result<(), String> {
    let unavailable = || "Personal-UIA-Kontakt konnte nicht geprüft werden.".to_owned();
    if instances.len() > harw_protocol::uia::MAX_PROFILE_ASSISTANTS
        || !host.persistent_uia_history_available()
    {
        return Err(unavailable());
    }
    let remote = open_private(remote_dir).map_err(|_| unavailable())?;
    let profile = load_profile(&remote).map_err(|_| unavailable())?;
    let root = open_private(&remote_dir.join(STORE)).map_err(|_| unavailable())?;
    let catalog = open_dir_at(root.as_fd(), Path::new("catalog"))
        .map_err(HostError::from)
        .and_then(PersonalUiaCatalog::from_directory)
        .map_err(|_| unavailable())?;
    let mut failed = false;
    for instance in instances {
        if !host.admits_owner_epoch(instance.coordinator.epoch) {
            return Err(unavailable());
        }
        let opened = profile
            .slot(&instance.key)
            .ok_or(HostError::Revoked)
            .and_then(|slot| slot.open_root(&root, &instance.key))
            .and_then(|dir| {
                let record = catalog.read(&instance.key)?.ok_or(HostError::Revoked)?;
                Ok((dir, record))
            });
        let (event, cleaned) = match opened {
            Ok((dir, record)) => {
                let policy = personal_uia_policy::current(&catalog, &record);
                (
                    advance(home, host, remote_dir, instance, &dir, &policy),
                    maintain(host, instance, &dir, &catalog, &record, &policy),
                )
            }
            Err(error) => (Err(error), Ok(())),
        };
        // Transient writer contention defers an unclaimed occurrence. Never
        // log event IDs, device identifiers, model output or owner data.
        for done in [event, cleaned] {
            if !matches!(done, Ok(()) | Err(HostError::Busy(_))) {
                failed = true;
            }
        }
    }
    if failed { Err(unavailable()) } else { Ok(()) }
}

/// Apply the owner's retention, also while the instance is paused.
fn maintain(
    host: &SessionHost,
    instance: &AssistantInstanceRef,
    dir: &File,
    catalog: &PersonalUiaCatalog,
    record: &PersonalUiaRecord,
    policy: &EffectivePolicy,
) -> Result<(), HostError> {
    // Without a policy this takes no lock.
    if policy.stored.is_none() {
        return Ok(());
    }
    host.with_live_catalog_epoch(instance.coordinator.epoch, || {
        catalog.with_exact_records(&[record], || {
            personal_uia_policy::maintain(dir, catalog, record)
        })
    })
    // Another owner effect is running. The next wake tries again.
    .unwrap_or(Ok(()))
}

/// Whether the owner's policy allows an opening about this topic.
fn allows(policy: &EffectivePolicy, topic: &Topic) -> bool {
    policy.runs(AssistantBackgroundMode::Observe) && policy.topic(&[&topic.fact, &topic.space])
}

/// [`allows`] for every topic of one opening.
fn covers(policy: &EffectivePolicy, topic: &Topic, basis: &Basis) -> bool {
    allows(policy, topic) && basis.other().is_none_or(|other| allows(policy, other))
}

fn language(home: &Path) -> UiLanguage {
    crate::onboarding::setup_language(home).unwrap_or(UiLanguage::English)
}

fn advance(
    home: &Path,
    host: &SessionHost,
    remote: &Path,
    instance: &AssistantInstanceRef,
    dir: &File,
    policy: &EffectivePolicy,
) -> Result<(), HostError> {
    let preview = storage::read::<Outbox>(dir, &instance.key)?;
    if !preview
        .events
        .iter()
        .any(|e| e.in_flight() || e.state.cancellable())
    {
        return consider(home, host, remote, instance, dir, &preview, policy);
    }
    let _worker = storage::exclusive(dir, ".outreach-driver.lock")?;
    let Some(Selected {
        occurrence,
        authorized,
        basis,
        publishing,
    }) = select(host, instance, dir, policy)?
    else {
        return Ok(());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let target = runtime.block_on(Target::open(
        home,
        &authorized.device,
        Some(instance.key.instance_id.as_str()),
    ));
    let Ok(target) = target else {
        // The authorized device may have disappeared while queued. No
        // inference or substitution of another device is permitted.
        if !publishing {
            suppress(
                host,
                instance,
                dir,
                occurrence,
                Suppression::AuthorizationChanged,
            )?;
        }
        return Err(HostError::Revoked);
    };
    if target.remote_dir() != remote || &target.record().instance != &instance.key {
        return Err(HostError::Revoked);
    }
    let pinned = dir.metadata()?;
    let attempt = Arc::new(Attempt {
        home: home.to_owned(),
        host: host.clone(),
        instance: instance.clone(),
        target,
        directory: (pinned.dev(), pinned.ino()),
        occurrence,
        authorized,
        basis,
        held_back: AtomicBool::new(false),
        admitted: AtomicBool::new(false),
    });
    if publishing {
        return attempt.reconcile();
    }

    let changed = || {
        suppress(
            host,
            instance,
            dir,
            occurrence,
            Suppression::AuthorizationChanged,
        )
    };
    let reservation = match attempt.reserve() {
        Ok(Decision::Unmetered) => None,
        Ok(Decision::Granted(reservation)) => Some(reservation),
        // The row stays queued and is offered again at a later wake.
        Ok(Decision::Waiting(reason)) => {
            tracing::debug!(%reason, "a personal opening stays queued");
            return Ok(());
        }
        Err(HostError::Revoked | HostError::NotFound | HostError::Denied(_)) => return changed(),
        Err(other) => return Err(other),
    };
    let started = Instant::now();
    let prepared = match attempt.prepare() {
        Ok(Some(prepared)) => prepared,
        refused => {
            // No model was called.
            if let Some(reservation) = reservation {
                reservation.release();
            }
            return match refused {
                Err(HostError::Revoked | HostError::NotFound | HostError::Denied(_)) => changed(),
                Err(other) => Err(other),
                Ok(_) => Ok(()),
            };
        }
    };
    let composed = runtime.block_on(attempt.compose(&prepared));
    if composed.is_err() && attempt.held_back_unsent() {
        // Nothing was used, and the policy never costs the owner an opening.
        if let Some(reservation) = reservation {
            reservation.release();
        }
        return requeue(host, instance, dir, occurrence);
    }
    let outcome = match composed {
        Ok(Composed::Message(text)) => attempt.publish(&prepared.horizon, &text),
        Ok(Composed::Silence) => suppress(host, instance, dir, occurrence, Suppression::NoOpening),
        // The request was used, so nothing asks the model again.
        Ok(Composed::Refused) => {
            suppress(host, instance, dir, occurrence, Suppression::OutputRejected)
        }
        Err(error) => Err(error),
    };
    if let Some(reservation) = reservation {
        // The composer does not report its tokens, so all of them count.
        reservation.settle(Usage {
            model_calls: Some(1),
            wakes: Some(1),
            wall_seconds: Some(started.elapsed().as_secs().saturating_add(1)),
            ..Usage::default()
        });
    }
    if outcome.is_err() {
        // Only a composing row can be suppressed here. A publishing row may
        // already be durable in chat and must be reconciled on the next wake.
        suppress(host, instance, dir, occurrence, Suppression::Uncertain)?;
    }
    outcome
}

/// Look for one occasion among the standing topics, recorded results first.
/// This only queues it. A later wake delivers it on the same path as a single
/// approval.
fn consider(
    home: &Path,
    host: &SessionHost,
    remote: &Path,
    instance: &AssistantInstanceRef,
    dir: &File,
    preview: &Outbox,
    policy: &EffectivePolicy,
) -> Result<(), HostError> {
    // Without `considered` the search starts again as soon as it is allowed.
    if !policy.runs(AssistantBackgroundMode::Observe) || !preview.may_open(Timestamp::now())? {
        return Ok(());
    }
    let _worker = storage::exclusive(dir, ".outreach-driver.lock")?;
    let preview = storage::read::<Outbox>(dir, &instance.key)?;
    if !preview.may_open(Timestamp::now())? {
        return Ok(());
    }
    let standing = preview
        .standing
        .as_ref()
        .map_or(&[][..], |standing| &standing.topics);
    let topics: Vec<&AllowedTopic> = standing
        .iter()
        .filter(|row| allows(policy, &row.topic))
        .collect();
    if topics.is_empty() && !standing.is_empty() {
        return Ok(());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let pinned = dir.metadata()?;
    let mut failure = None;
    for (index, first) in topics.iter().enumerate() {
        if topics[..index].iter().any(|row| row.device == first.device) {
            continue;
        }
        let opened = runtime.block_on(Target::open(
            home,
            &first.device,
            Some(instance.key.instance_id.as_str()),
        ));
        // A device that is gone supplies no evidence. No other one replaces it.
        let Ok(target) = opened else { continue };
        if target.remote_dir() != remote || target.record().instance != instance.key {
            continue;
        }
        let mount = Mount {
            home,
            host,
            instance,
            target: &target,
            directory: (pinned.dev(), pinned.ino()),
        };
        let rows: Vec<&AllowedTopic> = topics
            .iter()
            .copied()
            .filter(|row| row.device == first.device)
            .collect();
        for pass in [Pass::Recorded, Pass::Chosen] {
            if !pass.kinds().iter().any(|kind| preview.open_to(*kind)) {
                continue;
            }
            for (index, row) in rows.iter().enumerate() {
                let others = match pass {
                    Pass::Recorded => Vec::new(),
                    Pass::Chosen => {
                        kinds::pairs(&preview, row, rows.get(index + 1..).unwrap_or_default())
                    }
                };
                match mount.offer(pass, row, &others) {
                    Ok(ContactDecision::Eligible) => return Ok(()),
                    Ok(_) => {}
                    Err(error) if gone(&error) => {}
                    Err(error @ HostError::Busy(_)) => return Err(error),
                    Err(error) => failure = Some(error),
                }
            }
        }
    }
    let mut store = Transaction::<Outbox>::begin(dir, &instance.key)?;
    // A changed choice deserves a new search at the next wake.
    if store.data.revision == preview.revision {
        store.data.considered(Timestamp::now());
        host.with_live_catalog_epoch(instance.coordinator.epoch, || store.save())
            .ok_or(HostError::Revoked)??;
    }
    failure.map_or(Ok(()), Err)
}

/// One look over the standing topics of a device.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// Results which the notebook already holds.
    Recorded,
    /// Reasons from the topics themselves.
    Chosen,
}

impl Pass {
    fn kinds(self) -> &'static [OutreachKind] {
        match self {
            Self::Recorded => &[
                OutreachKind::ResearchFinding,
                OutreachKind::ReflectionSummary,
            ],
            Self::Chosen => &[
                OutreachKind::FollowUp,
                OutreachKind::Connection,
                OutreachKind::TopicQuestion,
                OutreachKind::Suggestion,
            ],
        }
    }
}

/// A right or a source that is no longer there is no failure of the search.
fn gone(error: &HostError) -> bool {
    matches!(
        error,
        HostError::Revoked | HostError::NotFound | HostError::Denied(_)
    )
}

/// The only entry for a contact that no single approval covers. It queues an
/// eligible one, never sends and never raises the contact mode. The caller
/// holds the evidence guard and the outbox lock.
pub(super) fn propose(
    store: &mut Transaction<'_, Outbox>,
    candidate: &ContactCandidate,
    basis: &Basis,
    evidence: &Evidence<'_>,
    horizon: &AssistantInteractionHorizon,
    now: Timestamp,
) -> Result<ContactDecision, HostError> {
    let decision = store.data.propose_for(
        candidate,
        basis,
        &evidence.authorization,
        horizon.available(),
        now,
    )?;
    if decision == ContactDecision::Eligible {
        store.save()?;
    }
    Ok(decision)
}

/// The one opening that this wake works on.
struct Selected {
    occurrence: ContentDigest,
    authorized: Authorization,
    basis: Basis,
    /// Its publication was interrupted and is only reconciled.
    publishing: bool,
}

impl Selected {
    fn of(event: &Opening, publishing: bool) -> Self {
        Self {
            occurrence: event.occurrence,
            authorized: event.authorization.clone(),
            basis: event.basis.clone(),
            publishing,
        }
    }
}

fn select(
    host: &SessionHost,
    instance: &AssistantInstanceRef,
    dir: &File,
    policy: &EffectivePolicy,
) -> Result<Option<Selected>, HostError> {
    let mut store = Transaction::<Outbox>::begin(dir, &instance.key)?;
    let now = Timestamp::now();
    if store.data.recover(now) {
        host.with_live_catalog_epoch(instance.coordinator.epoch, || store.save())
            .ok_or(HostError::Revoked)??;
    }
    if let Some(event) = store
        .data
        .events
        .iter()
        .find(|row| matches!(row.state, State::Publishing { .. }))
    {
        return Ok(Some(Selected::of(event, true)));
    }
    for event in &store.data.events {
        if covers(policy, &event.authorization.topic, &event.basis)
            && store.data.permitted(event, now)?
        {
            return Ok(Some(Selected::of(event, false)));
        }
    }
    Ok(None)
}

fn suppress(
    host: &SessionHost,
    instance: &AssistantInstanceRef,
    dir: &File,
    occurrence: ContentDigest,
    reason: Suppression,
) -> Result<(), HostError> {
    let mut store = Transaction::<Outbox>::begin(dir, &instance.key)?;
    let index = store.data.index(occurrence)?;
    let row = &mut store.data.events[index];
    if row.state.cancellable() {
        row.suppress(reason);
        host.with_live_catalog_epoch(instance.coordinator.epoch, || store.save())
            .ok_or(HostError::Revoked)??;
    }
    Ok(())
}

/// Only for an attempt of which no request was sent.
fn requeue(
    host: &SessionHost,
    instance: &AssistantInstanceRef,
    dir: &File,
    occurrence: ContentDigest,
) -> Result<(), HostError> {
    let epoch = instance.coordinator.epoch;
    let mut store = Transaction::<Outbox>::begin(dir, &instance.key)?;
    let index = store.data.index(occurrence)?;
    if give_back(&mut store.data.events[index], epoch) {
        host.with_live_catalog_epoch(epoch, || store.save())
            .ok_or(HostError::Revoked)??;
    }
    Ok(())
}

/// The owner may have withdrawn the opening in the meantime. That stays.
fn give_back(row: &mut Opening, epoch: NonZeroU64) -> bool {
    let composing = row.state == State::Composing { epoch };
    if composing {
        row.state = State::Queued;
        row.attempted_at = None;
    }
    composing
}

/// One open target together with the exact instance mounted here.
struct Mount<'a> {
    home: &'a Path,
    host: &'a SessionHost,
    instance: &'a AssistantInstanceRef,
    target: &'a Target,
    directory: (u64, u64),
}

impl Mount<'_> {
    /// Returns the digest of the current owner device for this instance.
    fn require(
        &self,
        dir: &File,
        record: &PersonalUiaRecord,
        epoch: NonZeroU64,
    ) -> Result<ContentDigest, HostError> {
        let metadata = dir.metadata()?;
        if self.directory != (metadata.dev(), metadata.ino())
            || epoch != self.instance.coordinator.epoch
            || !self.host.admits_owner_epoch(epoch)
            || !record.is_active()
            || !record.lifecycle.visible_at(epoch)
            || !crate::personal_uia_lifecycle::hosted_here(self.home, record)
            || record.instance != self.instance.key
            || record.coordinator_node != self.instance.coordinator.node
            || record.coordinator_key != self.instance.coordinator.key_fingerprint
            || harw_home::active_profile_name(self.home) != self.target.profile_name()
        {
            return Err(HostError::Revoked);
        }
        owner(record, self.target.member())
    }

    /// Hold the recorded results through `effect`, but open the notebook only
    /// for a kind that rests on them.
    fn with_records<T>(
        &self,
        wanted: bool,
        (dir, catalog): (&File, &PersonalUiaCatalog),
        record: &PersonalUiaRecord,
        epoch: NonZeroU64,
        effect: impl FnOnce(Vec<Recorded>) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        if wanted {
            with_recorded(self.home, self.target, dir, catalog, record, epoch, effect)
        } else {
            effect(Vec::new())
        }
    }

    /// Queue the first eligible reason for `row`. `others` may be its second
    /// topic. Locks are taken in the order evidence, notebook, outbox.
    fn offer(
        &self,
        pass: Pass,
        row: &AllowedTopic,
        others: &[&AllowedTopic],
    ) -> Result<ContactDecision, HostError> {
        self.target
            .with_current_work_directory_at_live_epoch(|dir, catalog, record, epoch| {
                let policy = personal_uia_policy::current(catalog, record);
                if self.require(dir, record, epoch)? != row.owner || !allows(&policy, &row.topic) {
                    return Err(HostError::Revoked);
                }
                // A topic without its right takes no place from a later one.
                let partners = others
                    .iter()
                    .filter(|other| allows(&policy, &other.topic))
                    .map(|other| kinds::partner(self.home, self.target, dir, record, &other.topic))
                    .filter(|found| !found.as_ref().is_err_and(gone))
                    .take(kinds::MAX_PARTNERS)
                    .collect::<Result<Vec<_>, _>>()?;
                authority::with_evidence(self.home, self.target, dir, record, &row.topic, |input| {
                    let wanted = pass == Pass::Recorded;
                    self.with_records(wanted, (dir, catalog), record, epoch, |records| {
                        let mut store = Transaction::<Outbox>::begin(dir, &self.instance.key)?;
                        let grounds = Grounds {
                            store: &store.data,
                            authorization: &input.authorization,
                            language: language(self.home),
                            now: Timestamp::now(),
                        };
                        let reasons = match pass {
                            Pass::Recorded => grounds.recorded(&records)?,
                            Pass::Chosen => grounds.chosen(&partners)?,
                        };
                        self.propose_first(&mut store, dir, record, &input, reasons)
                    })
                })
            })
    }

    /// The caller holds every guard of [`Self::offer`].
    fn propose_first(
        &self,
        store: &mut Transaction<'_, Outbox>,
        dir: &File,
        record: &PersonalUiaRecord,
        input: &Evidence<'_>,
        reasons: Vec<(Basis, Timestamp)>,
    ) -> Result<ContactDecision, HostError> {
        let auth = &input.authorization;
        // Without a reason nothing authorizes a contact.
        let mut decision = ContactDecision::SourceNotAuthorized;
        for (basis, until) in reasons {
            let partner =
                authority::partner_stands(self.home, self.target, dir, record, auth, &basis);
            let until = match partner {
                Ok(end) => end.map_or(until, |end| until.min(end)),
                Err(error) if gone(&error) => continue,
                Err(error) => return Err(error),
            };
            let horizon =
                self.host
                    .inspect_persistent_uia_interaction(&AssistantInteractionCheck {
                        instance: self.instance,
                        record: self.target.record(),
                        member: self.target.member(),
                        grant_revision: auth.send_revision,
                        grant_expiry: auth.send_expires_at,
                        occurrence: basis.occurrence(auth)?,
                    })?;
            let now = Timestamp::now();
            let candidate = store.data.candidate_for(auth, &basis, until, now)?;
            decision = propose(store, &candidate, &basis, input, &horizon, now)?;
            if decision == ContactDecision::Eligible {
                break;
            }
        }
        Ok(decision)
    }
}

struct Attempt {
    home: PathBuf,
    host: SessionHost,
    instance: AssistantInstanceRef,
    target: Target,
    directory: (u64, u64),
    occurrence: ContentDigest,
    authorized: Authorization,
    basis: Basis,
    /// The policy refused a request of this attempt.
    held_back: AtomicBool,
    /// A request was admitted, so it may have been sent.
    admitted: AtomicBool,
}

struct Prepared {
    horizon: AssistantInteractionHorizon,
    persona: PersonalPersonaOverrides,
    text: Zeroizing<String>,
    /// What the kind of the opening adds to its topic.
    support: Option<Zeroizing<String>>,
    /// Added to a finding by the host, never sent to the model.
    source: Option<String>,
    talk: Option<Talk>,
}

/// Whether the main conversation may be remembered at all. The caller holds
/// the catalog lock.
fn remembers(dir: &File, record: &PersonalUiaRecord, policy: &EffectivePolicy) -> bool {
    may_remember(dir, &record.canonical_session) && policy.captures_memory()
}

/// The same age as for the daily look back.
fn oldest_talk(policy: &EffectivePolicy, now: Timestamp) -> Option<Timestamp> {
    let days = policy
        .stored
        .as_ref()
        .and_then(|stored| stored.settings.retention.memory_days)
        .unwrap_or(DEFAULT_TALK_DAYS);
    now.checked_sub(SignedDuration::from_hours(i64::from(days) * 24))
        .ok()
}

enum Composed {
    Message(String),
    Silence,
    /// The complete answer failed the check of its kind.
    Refused,
}

impl Attempt {
    fn check(&self) -> AssistantInteractionCheck<'_> {
        AssistantInteractionCheck {
            instance: &self.instance,
            record: self.target.record(),
            member: self.target.member(),
            grant_revision: self.authorized.send_revision,
            grant_expiry: self.authorized.send_expires_at,
            occurrence: self.occurrence,
        }
    }

    fn mount(&self) -> Mount<'_> {
        Mount {
            home: &self.home,
            host: &self.host,
            instance: &self.instance,
            target: &self.target,
            directory: self.directory,
        }
    }

    fn require_target(
        &self,
        dir: &File,
        record: &PersonalUiaRecord,
        epoch: NonZeroU64,
    ) -> Result<(), HostError> {
        if self.mount().require(dir, record, epoch)? != self.authorized.owner {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    /// Only an authority error leaves this as one that may suppress the row.
    /// A failure of the ledger itself keeps it queued.
    fn reserve(&self) -> Result<Decision, HostError> {
        let demand = Demand {
            model_calls: Bound::Known(1),
            tokens: Bound::Unknown,
            cost_micro_usd: Bound::Unknown,
            wall_seconds: Bound::Known(OPENING_WALL_SECS),
            wakes: Bound::Known(1),
            ..Demand::default()
        };
        let remote = self.target.remote_dir();
        self.target
            .with_current_work_directory_at_live_epoch(|dir, catalog, record, epoch| {
                self.require_target(dir, record, epoch)?;
                let policy = personal_uia_policy::current(catalog, record);
                if !covers(&policy, &self.authorized.topic, &self.basis) {
                    return Ok(Decision::Waiting(Refusal::Scope));
                }
                Budget::of(remote, dir, catalog, record)
                    .and_then(|budget| {
                        let id = format!("opening-{}", self.occurrence);
                        budget.reserve(&id, &demand, Want::Observe)
                    })
                    .map_err(|error| match error {
                        HostError::Busy(_) => error,
                        _ => HostError::Storage("assistant policy budget unavailable".into()),
                    })
            })
    }

    /// The owner may pause or narrow the policy while the model is called.
    fn allowed(&self) -> Result<bool, HostError> {
        self.target
            .with_current_work_directory_at_live_epoch(|_, catalog, record, _| {
                let policy = personal_uia_policy::current(catalog, record);
                Ok(covers(&policy, &self.authorized.topic, &self.basis))
            })
    }

    /// The provider sends nothing before [`Self::still_current`] agrees.
    fn held_back_unsent(&self) -> bool {
        self.held_back.load(Ordering::Acquire) && !self.admitted.load(Ordering::Acquire)
    }

    /// Check the whole authority again, also the evidence of the kind, and
    /// hold it through `apply`. Locks are taken in the order evidence,
    /// notebook, outbox. `told` are the messages whose text a request is about
    /// to send. If the owner withheld one of them since, it is held back.
    fn guarded<T>(
        &self,
        expected: State,
        told: &[ItemId],
        apply: impl FnOnce(
            Evidence<'_>,
            Support,
            &mut Transaction<'_, Outbox>,
            usize,
        ) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.target
            .with_current_work_directory_at_live_epoch(|dir, catalog, record, epoch| {
                self.require_target(dir, record, epoch)?;
                // This takes the send grant itself, so it cannot run below.
                let partner = self
                    .basis
                    .other()
                    .map(|topic| kinds::partner(&self.home, &self.target, dir, record, topic))
                    .transpose()?;
                authority::with_evidence(
                    &self.home,
                    &self.target,
                    dir,
                    record,
                    &self.authorized.topic,
                    |input| {
                        if input.authorization != self.authorized {
                            return Err(HostError::Revoked);
                        }
                        authority::partner_stands(
                            &self.home,
                            &self.target,
                            dir,
                            record,
                            &self.authorized,
                            &self.basis,
                        )?;
                        let wanted = Pass::Recorded.kinds().contains(&self.basis.kind());
                        let mount = self.mount();
                        mount.with_records(wanted, (dir, catalog), record, epoch, |records| {
                            let mut store = Transaction::<Outbox>::begin(dir, &self.instance.key)?;
                            let index = store.data.index(self.occurrence)?;
                            let event = &store.data.events[index];
                            let now = Timestamp::now();
                            if event.authorization != self.authorized
                                || event.basis != self.basis
                                // A finding always names its stored result.
                                || event.kind() != self.basis.kind()
                                || event.state != expected
                                || !store.data.permitted(event, now)?
                            {
                                return Err(HostError::Revoked);
                            }
                            let grounds = Grounds {
                                store: &store.data,
                                authorization: &self.authorized,
                                language: language(&self.home),
                                now,
                            };
                            let mut support =
                                grounds.support(&self.basis, partner.as_ref(), &records)?;
                            let policy = personal_uia_policy::current(catalog, record);
                            // Only the request needs the earlier message itself
                            // and the recent talk.
                            if expected == State::Queued {
                                let instance = self.target.instance_dir();
                                let earlier = support.earlier.take();
                                if let Some(receipt) = &earlier {
                                    let texts =
                                        canonical_texts(&instance, dir, record, &[receipt])?;
                                    support.text = texts.into_iter().next().map(Zeroizing::new);
                                }
                                if remembers(dir, record, &policy) {
                                    let earlier = earlier.map(|receipt| receipt.sequence);
                                    support.talk = oldest_talk(&policy, now).and_then(|oldest| {
                                        kinds::recent_talk(&instance, dir, record, oldest, earlier)
                                    });
                                }
                            }
                            if !told.is_empty()
                                && !(remembers(dir, record, &policy)
                                    && kinds::may_tell(dir, record, told))
                            {
                                self.held_back.store(true, Ordering::Release);
                                return Err(HostError::Revoked);
                            }
                            apply(input, support, &mut store, index)
                        })
                    },
                )
            })
    }

    fn composing(&self) -> State {
        State::Composing {
            epoch: self.instance.coordinator.epoch,
        }
    }

    fn prepare(&self) -> Result<Option<Prepared>, HostError> {
        self.guarded(State::Queued, &[], |input, support, store, index| {
            let horizon = self
                .host
                .inspect_persistent_uia_interaction(&self.check())?;
            let now = Timestamp::now();
            let event = &store.data.events[index];
            let refused = if horizon.receipt.is_some() {
                // This earlier canonical item forbids another attempt. Only a
                // durable Publishing intent proves the exact processor, grant
                // and body digest needed to associate a receipt with a row.
                Some(Suppression::AlreadyPublished)
            } else if !horizon.available() {
                Some(Suppression::Unanswered)
            } else if horizon
                .last_activity
                .is_some_and(|last| last > event.created_at)
            {
                Some(Suppression::ConversationChanged)
            } else if horizon
                .last_activity
                .is_some_and(|last| now.duration_since(last) < CONVERSATION_GAP)
            {
                return Ok(None);
            } else {
                match store.data.assess(event, true, now)? {
                    ContactDecision::Eligible => None,
                    ContactDecision::Paused
                    | ContactDecision::TooEarly
                    | ContactDecision::QuietHours
                    | ContactDecision::Cooldown => return Ok(None),
                    ContactDecision::Unanswered => Some(Suppression::Unanswered),
                    ContactDecision::Expired => Some(Suppression::Expired),
                    _ => Some(Suppression::AuthorizationChanged),
                }
            };
            let event = &mut store.data.events[index];
            if let Some(reason) = refused {
                event.suppress(reason);
                store.save()?;
                return Ok(None);
            }
            event.attempted_at = Some(now);
            event.state = self.composing();
            store.save()?;
            Ok(Some(Prepared {
                horizon,
                persona: input.persona.clone(),
                text: Zeroizing::new(input.text.to_owned()),
                support: support.text,
                source: support.source,
                talk: support.talk,
            }))
        })
    }

    fn still_current(&self, expected: &AssistantInteractionHorizon, told: &[ItemId]) -> bool {
        match self.allowed() {
            Ok(true) => {}
            Ok(false) => {
                self.held_back.store(true, Ordering::Release);
                return false;
            }
            Err(_) => return false,
        }
        let checked = self.guarded(self.composing(), told, |_, _, store, index| {
            let current = self
                .host
                .inspect_persistent_uia_interaction(&self.check())?;
            if &current != expected
                || !store
                    .data
                    .permitted(&store.data.events[index], Timestamp::now())?
            {
                return Err(HostError::Revoked);
            }
            Ok(())
        });
        if checked.is_ok() {
            self.admitted.store(true, Ordering::Release);
        }
        checked.is_ok()
    }

    async fn compose(self: &Arc<Self>, prepared: &Prepared) -> Result<Composed, HostError> {
        let record = self.target.record();
        let route = record.model_route.as_ref().ok_or(HostError::Revoked)?;
        let profile = harw_home::profile_dir(&self.home, self.target.profile_name())
            .map_err(|_| HostError::Revoked)?;
        let processor = ProcessorRoutePolicy::new(&self.home, &profile)?;
        let config = processor.load()?;
        let resolver = crate::secret_store::open_personal_uia_secret_resolver(
            &self.home,
            &config,
            &route.provider,
        )
        .map_err(|_| HostError::Revoked)?
        .map(|r| Arc::new(r) as Arc<dyn SecretResolver + Send + Sync>);
        let mut composer = build_personal_uia_composer(
            &self.instance,
            record,
            processor.spec().clone(),
            ModelSource::Configured,
            resolver,
        )
        .map_err(|_| HostError::Revoked)?;
        let attempt = Arc::clone(self);
        let horizon = prepared.horizon.clone();
        let told = prepared
            .talk
            .as_ref()
            .map(Talk::messages)
            .unwrap_or_default();
        let check = Arc::new(move || attempt.still_current(&horizon, &told));
        let sources: Vec<&str> = [Some(&prepared.text), prepared.support.as_ref()]
            .into_iter()
            .flatten()
            .map(|text| text.as_str())
            .collect();
        let talk = prepared.talk.as_ref();
        let pairs: Vec<(&str, &str)> = talk
            .into_iter()
            .flat_map(|talk| &talk.pairs)
            .map(|pair| (pair.person.as_str(), pair.assistant.as_str()))
            .collect();
        let answer = talk
            .and_then(|talk| talk.answer.as_ref())
            .map(|(_, text)| text.as_str());
        let kind = self.basis.kind();
        let opening = composer
            .compose_personal_interaction(
                &self.authorized.processor,
                &prepared.persona,
                self.authorized.persona_digest,
                kind.wire(),
                &sources,
                &pairs,
                answer,
                check,
            )
            .await
            .map_err(|_| HostError::Revoked)?;
        if opening.refused {
            return Ok(Composed::Refused);
        }
        Ok(match opening.text {
            Some(text) => complete(kind, text, prepared.source.as_deref()),
            None => Composed::Silence,
        })
    }

    fn publish(&self, expected: &AssistantInteractionHorizon, text: &str) -> Result<(), HostError> {
        if !self.allowed()? {
            return Err(HostError::Revoked);
        }
        self.guarded(self.composing(), &[], |_, _, store, index| {
            // The policy decides again after the model call, directly before
            // the durable intent. An answer or another opening ends it here.
            let current = self
                .host
                .inspect_persistent_uia_interaction(&self.check())?;
            let now = Timestamp::now();
            let event = &store.data.events[index];
            if &current != expected
                || store.data.assess(event, current.available(), now)? != ContactDecision::Eligible
            {
                return Err(HostError::Revoked);
            }
            let deadline = store.data.write_deadline(index, now)?;
            store.data.events[index].state = State::Publishing {
                epoch: self.instance.coordinator.epoch,
                text_digest: ContentDigest::of(text.as_bytes()),
            };
            // Serialize intent -> canonical append -> receipt. Policy mutations
            // cannot pass this lock until success or an uncertain outcome.
            store.save()?;
            let receipt = self.host.publish_persistent_uia_interaction(
                &self.check(),
                expected,
                text,
                deadline,
            )?;
            store.data.events[index].reconcile(self.target.record(), Some(receipt))?;
            store.save()
        })
    }

    fn reconcile(&self) -> Result<(), HostError> {
        // The fact may already be gone. Recovery inspects only the exact
        // message receipt under current conversation authority, never the
        // old prompt, model or evidence. There is no append on this path.
        self.target
            .with_current_work_directory_at_live_epoch(|dir, _, record, epoch| {
                self.require_target(dir, record, epoch)?;
                let send = self.target.current_send_grant()?;
                self.target
                    .with_current_work_grant(epoch, send.revision, send.expires_at, || {
                        let mut store = Transaction::<Outbox>::begin(dir, &record.instance)?;
                        let index = store.data.index(self.occurrence)?;
                        let event = &mut store.data.events[index];
                        let check = AssistantInteractionCheck {
                            grant_revision: send.revision,
                            grant_expiry: send.expires_at,
                            ..self.check()
                        };
                        let horizon = self.host.inspect_persistent_uia_interaction(&check)?;
                        event.reconcile(record, horizon.receipt)?;
                        store.save()
                    })
            })
    }
}

/// Add the source of a finding to its text. One without its source, or one
/// that is too long with it, is never sent.
fn complete(kind: OutreachKind, text: String, source: Option<&str>) -> Composed {
    if kind != OutreachKind::ResearchFinding {
        return Composed::Message(text);
    }
    match source.map(|source| format!("{text} {source}")) {
        Some(whole) if whole.len() <= MAX_MESSAGE_BYTES => Composed::Message(whole),
        _ => Composed::Refused,
    }
}

/// Report new security incidents to the owner's inbox under a notify duty,
/// then do what the other granted duties of the assignments ask for. Called on
/// a blocking thread for the currently mounted local instances. It reads only
/// what the mandatory alerts already have, and none of them waits for it.
pub(crate) fn security_tick(
    home: &Path,
    host: &SessionHost,
    remote_dir: &Path,
    catalog: &PersonalUiaCatalog,
    dod_watch: Option<&DodOwnerHandle>,
    instances: &[AssistantInstanceRef],
) -> Result<(), HostError> {
    // Without a mounted dispatcher there is no verified inbox.
    let Some(owner) = dod_watch else {
        return Ok(());
    };
    let remote = open_private(remote_dir)?;
    let roster = load_profile(&remote)?;
    let root = open_private(&remote_dir.join(STORE))?;
    let profile = harw_home::active_profile_name(home);
    let identity = identity(&remote)?;
    let findings = Findings {
        home,
        owner,
        page: OnceCell::new(),
    };
    let mut failed = false;
    for instance in instances {
        if !host.admits_owner_epoch(instance.coordinator.epoch) {
            return Err(HostError::Revoked);
        }
        let pass = || -> Result<(), HostError> {
            let Some(record) = catalog
                .read_for_coordinator(instance)?
                .filter(PersonalUiaRecord::is_active)
            else {
                return Ok(());
            };
            let slot = roster.slot(&instance.key).ok_or(HostError::Revoked)?;
            let source = Source {
                home: home.to_owned(),
                remote: remote_dir.to_owned(),
                profile: profile.clone(),
                identity,
                instance: instance.clone(),
                directory: Arc::new(slot.open_root(&root, &instance.key)?),
            };
            source.current()?;
            SecurityPass {
                host,
                remote: &remote,
                source: &source,
                record: &record,
                findings: &findings,
            }
            .run()
        };
        // The caller logs without details.
        if !deferred(&pass()) {
            failed = true;
        }
    }
    if failed {
        Err(storage::invalid())
    } else {
        Ok(())
    }
}

/// Contention and a right that is gone are no failures of the lane.
fn deferred(done: &Result<(), HostError>) -> bool {
    matches!(
        done,
        Ok(())
            | Err(HostError::Busy(_)
                | HostError::Revoked
                | HostError::NotFound
                | HostError::Denied(_))
    )
}

/// The current findings, read at most once per tick and only when a message
/// could be sent. They are too old for the next tick.
struct Findings<'a> {
    home: &'a Path,
    owner: &'a DodOwnerHandle,
    /// None inside when the source does not show what it currently holds.
    page: OnceCell<Option<Snapshot>>,
}

impl Findings<'_> {
    /// This can wait for another process. The caller holds no guard.
    fn page(&self) -> Result<&Snapshot, HostError> {
        self.page
            .get_or_init(|| current_findings(self.home, self.owner))
            .as_ref()
            .ok_or_else(storage::invalid)
    }
}

/// What the source shows now. None if that is not certain.
fn current_findings(home: &Path, owner: &DodOwnerHandle) -> Option<Snapshot> {
    crate::dod_session_view::snapshot(
        home,
        SnapshotRequest {
            include_inbox: true,
            ..SnapshotRequest::default()
        },
        DodReadOptions::default(),
        Some(owner),
    )
    .ok()
    .filter(|page| {
        page.installed
            && page.inbox.is_some()
            && page.source == ExportSource::System
            && page.findings_state == SourceState::Readable
    })
}

/// One assignment with the notify duty and the device that granted it.
struct NotifyDuty {
    id: ContentDigest,
    member: VerifiedUserMembership,
    until: i64,
}

/// One pass over the notify duties of one instance.
struct SecurityPass<'a> {
    host: &'a SessionHost,
    remote: &'a File,
    source: &'a Source,
    record: &'a PersonalUiaRecord,
    findings: &'a Findings<'a>,
}

impl SecurityPass<'_> {
    /// At most one message per assignment. A failure of one does not stop the
    /// others.
    fn notify(&self) -> Result<(), HostError> {
        let duties = self.duties()?;
        self.align(&duties)?;
        if duties.is_empty() {
            return Ok(());
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let mut failed = false;
        for duty in &duties {
            if !deferred(&self.report(&runtime, duty)) {
                failed = true;
            }
        }
        if failed {
            Err(storage::invalid())
        } else {
            Ok(())
        }
    }

    /// Links, checks and own assessments come last, so that no optional message
    /// of this pass waits for them. A failure of one part does not stop the
    /// others.
    fn run(&self) -> Result<(), HostError> {
        let notified = self.notify();
        let followed = self.follow();
        let worked = self.work();
        if deferred(&notified) && deferred(&followed) && deferred(&worked) {
            Ok(())
        } else {
            Err(storage::invalid())
        }
    }

    fn follow(&self) -> Result<(), HostError> {
        let mut failed = false;
        for (member, grant) in notices::authorized_writers(self.source, self.record)? {
            if !deferred(&self.follow_device(&member, grant.expires_at.as_second())) {
                failed = true;
            }
        }
        if failed {
            Err(storage::invalid())
        } else {
            Ok(())
        }
    }

    /// Holds no guard, because a check builds its own runtime and can last
    /// longer than a minute.
    fn follow_device(&self, member: &VerifiedUserMembership, until: i64) -> Result<(), HostError> {
        let instance = &self.source.instance;
        if !Following::wanted(self.remote, &self.reader(member, until), instance)? {
            return Ok(());
        }
        let page = self.findings.page()?;
        if page.findings.is_empty() {
            return Ok(());
        }
        let Some(target) = self.open(member)? else {
            return Ok(());
        };
        if !self.host.admits_owner_epoch(instance.coordinator.epoch) {
            return Err(HostError::Revoked);
        }
        let investigator = Investigator::local(&target);
        Following {
            target: &target,
            snapshot: page,
            activity: &|| self.host.owner_dod_activity(member, page),
            check: &|limits| {
                investigator
                    .as_ref()
                    .ok_or(Refused::NotAllowed)?
                    .check(limits)
            },
        }
        .run()
    }

    fn work(&self) -> Result<(), HostError> {
        let mut failed = false;
        for (member, grant) in notices::authorized_writers(self.source, self.record)? {
            if !deferred(&self.work_device(&member, grant.expires_at.as_second())) {
                failed = true;
            }
        }
        if failed {
            Err(storage::invalid())
        } else {
            Ok(())
        }
    }

    /// Holds no guard and enters no runtime, because an assessment builds its
    /// own and waits for a model.
    fn work_device(&self, member: &VerifiedUserMembership, until: i64) -> Result<(), HostError> {
        let instance = &self.source.instance;
        if !Working::wanted(self.remote, &self.reader(member, until), instance)? {
            return Ok(());
        }
        let Some(target) = self.open(member)? else {
            return Ok(());
        };
        if !self.host.admits_owner_epoch(instance.coordinator.epoch) {
            return Err(HostError::Revoked);
        }
        let findings = self.findings;
        Working {
            target: Arc::new(target),
            home: &self.source.home,
            // The page of this tick can be too old after a check.
            page: &|| current_findings(findings.home, findings.owner).ok_or_else(storage::invalid),
        }
        .run()
    }

    /// None if this device cannot act here now. The short runtime ends before
    /// the caller goes on.
    fn open(&self, member: &VerifiedUserMembership) -> Result<Option<Target>, HostError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(runtime
            .block_on(Target::open(
                &self.source.home,
                &member.device,
                Some(self.source.instance.key.instance_id.as_str()),
            ))
            .ok())
    }

    fn reader<'r>(&'r self, member: &'r VerifiedUserMembership, until: i64) -> AssignedReader<'r> {
        let instance = &self.source.instance;
        AssignedReader {
            record: self.record,
            member,
            epoch: instance.coordinator.epoch,
            name: instance.key.instance_id.as_str(),
            until,
        }
    }

    fn duties(&self) -> Result<Vec<NotifyDuty>, HostError> {
        let mut duties = Vec::new();
        for (member, grant) in notices::authorized_writers(self.source, self.record)? {
            let until = grant.expires_at.as_second();
            let ids = AssignedSource::notifying(
                self.remote,
                &self.reader(&member, until),
                &self.source.instance,
            )?;
            duties.extend(ids.into_iter().map(|id| NotifyDuty {
                id,
                member: member.clone(),
                until,
            }));
        }
        Ok(duties)
    }

    /// Note when each duty was first seen. A profile that never had one gets
    /// neither a file nor a lock.
    fn align(&self, duties: &[NotifyDuty]) -> Result<(), HostError> {
        let instance = &self.source.instance;
        let directory = &self.source.directory;
        let ids: Vec<_> = duties.iter().map(|duty| duty.id).collect();
        let now = Timestamp::now();
        if !storage::read::<SecurityNotices>(directory, &instance.key)?.align(&ids, now) {
            return Ok(());
        }
        let mut store = Transaction::<SecurityNotices>::begin(directory, &instance.key)?;
        if store.data.align(&ids, now) {
            self.host
                .with_live_catalog_epoch(instance.coordinator.epoch, || store.save())
                .ok_or(HostError::Revoked)??;
        }
        Ok(())
    }

    fn report(
        &self,
        runtime: &tokio::runtime::Runtime,
        duty: &NotifyDuty,
    ) -> Result<(), HostError> {
        // Quiet hours and the minimum interval end here without any read of
        // the findings.
        let reader = self.reader(&duty.member, duty.until);
        if !AssignedSource::notice_contact(self.remote, &reader, duty.id, None)? {
            return Ok(());
        }
        let page = self.findings.page()?;
        if page.findings.is_empty() {
            return Ok(());
        }
        let opened = runtime.block_on(Target::open(
            &self.source.home,
            &duty.member.device,
            Some(self.source.instance.key.instance_id.as_str()),
        ));
        // A device that is gone receives nothing. No other one replaces it.
        let Ok(target) = opened else {
            return Ok(());
        };
        authority::with_security_writer(self.host, self.source, &target, |writer| {
            self.deliver(writer, &target, duty.id, page)
        })
        .map(|_| ())
    }

    /// Budget, contact limits and the occurrence are reserved in this order
    /// before the message. After that only a delivery which certainly wrote
    /// nothing gives the occurrence back.
    fn deliver(
        &self,
        writer: &SecurityWriter<'_>,
        target: &Target,
        id: ContentDigest,
        page: &Snapshot,
    ) -> Result<(), HostError> {
        let key = &writer.record.instance;
        let reader = AssignedReader {
            record: writer.record,
            member: target.member(),
            epoch: writer.epoch,
            name: key.instance_id.as_str(),
            until: writer.grant.expires_at.as_second(),
        };
        let mut store = Transaction::<SecurityNotices>::begin(writer.dir, key)?;
        let Some(since) = store.data.since(id) else {
            return Ok(());
        };
        let found = AssignedSource::notice(
            page,
            self.remote,
            &reader,
            &self.source.instance,
            id,
            since,
            &|record, at| store.data.settled(record, at),
        )?;
        let Some((incident, severity, at)) = found else {
            return Ok(());
        };
        let language =
            crate::onboarding::setup_language(&self.source.home).unwrap_or(UiLanguage::English);
        let changed = store.data.known(&incident);
        let notice = SecurityNotice::of(writer.record, &incident, severity, at, changed, language)?;
        if notices::reported(writer.dir, key, &notice.id)? {
            store.data.enter(&incident, at);
            return store.save();
        }

        let demand = Demand {
            wakes: Bound::Known(1),
            ..Demand::default()
        };
        let budget = Budget::of(
            &self.source.remote,
            writer.dir,
            writer.catalog,
            writer.record,
        )?;
        let reservation = match budget.reserve(notice.id.as_str(), &demand, Want::Observe)? {
            Decision::Unmetered => None,
            Decision::Granted(reservation) => Some(reservation),
            Decision::Waiting(reason) => {
                tracing::debug!(%reason, "an optional security message waits");
                return Ok(());
            }
        };
        let contact = AssignedSource::notice_contact(self.remote, &reader, id, Some(severity));
        if !matches!(contact, Ok(true)) {
            if let Some(reservation) = reservation {
                reservation.release();
            }
            return contact.map(|_| ());
        }
        let before = store.data.enter(&incident, at);
        store.save()?;
        let sent = notice.publish(writer, target.member());
        if matches!(sent, Err(HostError::Busy(_))) {
            store.data.restore(before);
            let restored = store.save();
            if let Some(reservation) = reservation {
                reservation.release();
            }
            return restored.and(sent);
        }
        if let Some(reservation) = reservation {
            reservation.settle(Usage {
                wakes: Some(1),
                ..Usage::default()
            });
        }
        sent
    }
}

impl Expiry<'_> {
    /// Count or empty notices over age. The row stays as a tombstone, so no
    /// retry publishes it again. An unread security or approval notice stays.
    pub(crate) fn notices(&self, apply: bool) -> Result<u32, HostError> {
        let key = &self.record.instance;
        let now = Timestamp::now();
        let expired = |rows: &Reminders| {
            let rows = rows
                .events
                .iter()
                .filter(|row| over_age(row, self.before, now));
            u32::try_from(rows.count()).unwrap_or(u32::MAX)
        };
        // Reading first creates no lock without an inbox.
        let count = expired(&storage::read::<Reminders>(self.dir, key)?);
        if !apply || count == 0 {
            return Ok(count);
        }
        let mut store = Transaction::<Reminders>::begin(self.dir, key)?;
        let count = expired(&store.data);
        for row in &mut store.data.events {
            if over_age(row, self.before, now) {
                row.body = None;
                row.delivery = ReadState::default();
            }
        }
        store.save()?;
        Ok(count)
    }
}

fn over_age(row: &Reminder, before: Timestamp, now: Timestamp) -> bool {
    row.body.as_ref().is_some_and(|body| {
        let required = matches!(
            body.kind,
            Some(AssistantNoticeKind::Security | AssistantNoticeKind::Approval)
        );
        body.created_at < before
            && row.retry_until.is_none_or(|until| until <= now)
            && !(required && row.delivery.read_at().is_none())
    })
}

#[cfg(test)]
mod tests {
    use harw_protocol::uia::AssistantPolicyStatus;
    use harw_session_host::uia_catalog::PersonalUiaPolicy;
    use harw_types::WorkId;
    use jiff::SignedDuration;

    use super::super::{
        inbox::Body,
        tests::{approved, fixture, private_directory, timing},
    };
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn an_opening_needs_a_running_policy_and_a_listed_fact_or_space() {
        let topic = Topic {
            space: "home".into(),
            fact: "Garden".into(),
        };
        let policy = |change: fn(&mut PersonalUiaPolicy)| {
            let mut policy = PersonalUiaPolicy {
                revision: 1,
                ..PersonalUiaPolicy::default()
            };
            change(&mut policy);
            EffectivePolicy {
                status: AssistantPolicyStatus::Stored,
                stored: Some(policy),
            }
        };
        assert!(allows(&policy(|_| {}), &topic));
        for (list, allowed) in [("garden", true), ("home", true), ("travel", false)] {
            let mut listed = policy(|_| {});
            if let Some(policy) = &mut listed.stored {
                policy.settings.topics = Some(vec![list.into()]);
            }
            assert_eq!(allows(&listed, &topic), allowed, "{list}");
        }
        assert!(!allows(&policy(|policy| policy.paused = true), &topic));
        let off = policy(|policy| policy.settings.background = AssistantBackgroundMode::Off);
        assert!(!allows(&off, &topic));
        let unreadable = EffectivePolicy {
            status: AssistantPolicyStatus::Unreadable,
            stored: None,
        };
        assert!(!allows(&unreadable, &topic));
    }

    #[test]
    fn talk_the_owner_keeps_out_of_memory_is_never_told() -> TestResult {
        use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
        let (folder, dir) = private_directory()?;
        let (record, _) = fixture()?;
        let policy = |capture: bool| {
            let mut policy = PersonalUiaPolicy {
                revision: 1,
                ..PersonalUiaPolicy::default()
            };
            policy.settings.memory_capture = capture;
            EffectivePolicy {
                status: AssistantPolicyStatus::Stored,
                stored: Some(policy),
            }
        };
        assert!(remembers(&dir, &record, &policy(true)));
        assert!(!remembers(&dir, &record, &policy(false)));

        let told = [ItemId::try_from_str("one")?, ItemId::try_from_str("two")?];
        assert!(kinds::may_tell(&dir, &record, &told));
        crate::personal_uia_persona::learning::exclude_message(
            &dir,
            &record.instance,
            None,
            &told[1],
            &|| true,
        )?;
        assert!(kinds::may_tell(&dir, &record, &told[..1]));
        assert!(!kinds::may_tell(&dir, &record, &told));

        let (other, excluded) = private_directory()?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(other.path().join(".personal-conversation-memory.json"))?;
        file.write_all(br#"{"version":1,"excluded":["session"]}"#)?;
        assert!(!remembers(&excluded, &record, &policy(true)));
        assert!(!kinds::may_tell(&excluded, &record, &told[..1]));

        // Without a transcript the message is written as before.
        let now = Timestamp::now();
        let oldest = oldest_talk(&policy(true), now).ok_or("no age")?;
        assert_eq!(now.duration_since(oldest), SignedDuration::from_hours(720));
        assert!(kinds::recent_talk(folder.path(), &dir, &record, oldest, None).is_none());
        Ok(())
    }

    #[test]
    fn the_policy_must_allow_both_topics_of_a_connection() {
        let topic = |fact: &str| Topic {
            space: "ideas".into(),
            fact: fact.into(),
        };
        let mut policy = PersonalUiaPolicy {
            revision: 1,
            ..PersonalUiaPolicy::default()
        };
        policy.settings.topics = Some(vec!["garden".into()]);
        let policy = EffectivePolicy {
            status: AssistantPolicyStatus::Stored,
            stored: Some(policy),
        };
        let pair = |fact| Basis::Connection {
            other: topic(fact),
            fact_revision: 1,
            fact_digest: ContentDigest::of(b"fact"),
            fact_grant_revision: NonZeroU64::MIN,
        };
        assert!(covers(&policy, &topic("garden"), &Basis::default()));
        assert!(!covers(&policy, &topic("garden"), &pair("travel")));
        assert!(!covers(&policy, &topic("travel"), &pair("garden")));
    }

    #[test]
    fn a_finding_is_only_complete_with_its_source_in_one_line() {
        let finding = OutreachKind::ResearchFinding;
        let text = || "The source changed.".to_owned();
        assert!(matches!(
            complete(finding, text(), Some("Source: docs.example.org.")),
            Composed::Message(whole) if whole == "The source changed. Source: docs.example.org."
        ));
        assert!(matches!(complete(finding, text(), None), Composed::Refused));
        let long = "x".repeat(MAX_MESSAGE_BYTES);
        assert!(matches!(
            complete(finding, text(), Some(&long)),
            Composed::Refused
        ));
        assert!(matches!(
            complete(OutreachKind::Suggestion, text(), None),
            Composed::Message(whole) if whole == text()
        ));
    }

    #[test]
    fn an_opening_held_back_before_its_request_waits_again() -> TestResult {
        let (_folder, dir) = private_directory()?;
        let (record, _) = fixture()?;
        let now = Timestamp::now();
        let epoch = NonZeroU64::MIN;
        let mut store = Transaction::<Outbox>::begin(&dir, &record.instance)?;
        store
            .data
            .issue(approved("sketch", now)?, timing(now)?, now)?;
        let row = &mut store.data.events[0];
        row.state = State::Composing { epoch };
        row.attempted_at = Some(now);
        assert!(!give_back(row, NonZeroU64::MAX));
        assert!(give_back(row, epoch));
        assert!(row.state == State::Queued && row.attempted_at.is_none());
        store.save()?;
        // A withdrawn one stays withdrawn.
        let row = &mut store.data.events[0];
        row.suppress(Suppression::Withdrawn);
        assert!(!give_back(row, epoch));
        Ok(())
    }

    #[test]
    fn only_a_real_failure_reports_the_security_lane_as_unavailable() {
        for error in [
            HostError::Busy("held".into()),
            HostError::Revoked,
            HostError::NotFound,
            HostError::Denied("limit".into()),
        ] {
            assert!(deferred(&Err(error)));
        }
        assert!(deferred(&Ok(())));
        assert!(!deferred(&Err(storage::invalid())));
    }

    #[test]
    fn notices_over_age_become_tombstones_except_unread_required_ones() -> TestResult {
        let (folder, dir) = private_directory()?;
        let (record, _) = fixture()?;
        let now = Timestamp::now();
        let ago = |days: i64| now.checked_sub(SignedDuration::from_hours(24 * days));
        let expiry = Expiry {
            dir: &dir,
            record: &record,
            before: ago(30)?,
        };
        assert_eq!(expiry.notices(true)?, 0);
        assert_eq!(std::fs::read_dir(folder.path())?.count(), 0);

        let row = |id: &str, kind, created_at, retry_until| {
            Ok::<_, Box<dyn std::error::Error>>(Reminder {
                id: WorkId::try_from_str(id)?,
                owner: ContentDigest::of(b"owner"),
                body: Some(Body {
                    grant_revision: NonZeroU64::MIN,
                    message: "text".into(),
                    due: created_at,
                    created_at,
                    kind,
                    source: None,
                    expires_at: None,
                }),
                delivery: ReadState::default(),
                retry_until,
            })
        };
        let mut store = Transaction::<Reminders>::begin(&dir, &record.instance)?;
        let research = Some(AssistantNoticeKind::Research);
        store.data.events = vec![
            row("old", research, ago(40)?, Some(ago(39)?))?,
            row("legacy", None, ago(40)?, None)?,
            row("new", research, ago(2)?, Some(ago(1)?))?,
            row("retry", research, ago(40)?, Some(Timestamp::MAX))?,
            row(
                "security",
                Some(AssistantNoticeKind::Security),
                ago(40)?,
                None,
            )?,
        ];
        store.save()?;
        drop(store);
        assert_eq!(expiry.notices(false)?, 2);
        assert_eq!(expiry.notices(true)?, 2);
        assert_eq!(expiry.notices(true)?, 0);
        let stored = storage::read::<Reminders>(&dir, &record.instance)?;
        let kept: Vec<_> = stored
            .events
            .iter()
            .filter(|row| row.body.is_some())
            .map(|row| row.id.as_str())
            .collect();
        assert_eq!(kept, ["new", "retry", "security"]);
        assert_eq!(stored.events.len(), 5);
        Ok(())
    }
}
