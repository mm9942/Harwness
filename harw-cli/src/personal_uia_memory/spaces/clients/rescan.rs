//! A one-shot, owner-initiated pass. Tickets live only on this mounted host.
//! No transcript or model reply goes into the ticket, a log, or a job file.
//! A confirmation launches at most one inference. Status is always read-only.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, TryLockError},
    task::Poll,
    time::{Duration, Instant},
};

use harw_protocol::PortError;
use harw_session_host::{record::RecordStore, uia_catalog::PersonalUiaCatalog};
use tokio::runtime::Handle;

use super::{
    chat_model::{self, Destination},
    chat_sources::{self, Collected},
    *,
};
use crate::{
    personal_uia_persona::learning::may_remember,
    personal_uia_provision::{STORE, open_private},
    personal_uia_sessions::{Sessions, review_conversations, transcript_root},
    personal_uia_workbench::setup::Source,
};

const MAX_TICKETS: usize = 64;
const RUN_LIFETIME: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub(super) struct Reviews {
    tickets: Mutex<HashMap<ContentDigest, Ticket>>,
}

struct Ticket {
    proof: ContentDigest,
    destination: Destination,
    space: String,
    expected: u64,
    expires: Timestamp,
    phase: Phase,
}

enum Phase {
    Preview,
    Running { started: Instant },
    Finished(Option<Counts>),
}

#[derive(Clone, Copy, Default)]
struct Counts {
    scanned: u32,
    skipped: u32,
    added: u32,
    existing: u32,
    limited: bool,
}

impl Ticket {
    fn live(&self, now: Timestamp) -> bool {
        now < self.expires
            && !matches!(&self.phase, Phase::Running { started } if started.elapsed() >= RUN_LIFETIME)
    }

    fn result(&self) -> Result<ResultView, HostError> {
        match &self.phase {
            Phase::Preview => Err(HostError::Revoked),
            Phase::Running { .. } => Ok(ResultView::RescanPending { proof: self.proof }),
            Phase::Finished(None) => Err(unavailable()),
            Phase::Finished(Some(n)) => Ok(ResultView::Rescanned {
                scanned: n.scanned,
                skipped: n.skipped,
                added: n.added,
                existing: n.existing,
                limited: n.limited,
            }),
        }
    }
}

/// A hosted profile has one effective pin for this device. A narrowed pin
/// with no write destination excludes all conversations, even on a manual run.
/// The conversation and individual message exclusions apply in addition.
pub(super) fn approved_target(
    enrollment: &Enrollment,
    state: &State,
    context: &Context<'_>,
) -> Result<WriteTarget, HostError> {
    let own = context.installed()?;
    if !enrollment.saves() || !may_remember(own.instance, &own.catalog.canonical_session) {
        return Err(HostError::Revoked);
    }
    enrollment
        .write_target(state, context)?
        .filter(|target| {
            target.learning != AssistantMemoryLearning::Off
                && target.state == TargetState::Ready
                && target.selection > 0
                && target
                    .space
                    .as_ref()
                    .and_then(|name| state.spaces.get(name))
                    .is_some_and(|space| space.online && !space.shared && space.external.is_none())
        })
        .ok_or(HostError::Revoked)
}

fn owner_key(
    source: &Source,
    context: &Installed<'_, '_>,
    grant: (NonZeroU64, Timestamp),
    sharing: NonZeroU64,
) -> Result<ContentDigest, HostError> {
    digest(&(
        "uia-memory-scan-owner/v1",
        &source.instance,
        &context.identity,
        context.catalog,
        grant,
        sharing,
    ))
}

// The host already holds the catalog read guard for this exact record during
// admission and frame delivery. Read policy there without acquiring it again.
fn require_capture(source: &Source, record: &PersonalUiaRecord) -> Result<(), HostError> {
    let directory = open_private(&source.remote.join(STORE).join("catalog"))?;
    let catalog = PersonalUiaCatalog::from_directory(directory)?;
    if !catalog.policy(record)?.settings.memory_capture {
        return Err(HostError::Revoked);
    }
    Ok(())
}

impl Reviews {
    /// A preview must still be the current unconfirmed ticket. A pending
    /// receipt may describe work that finished before it could be sent.
    pub(super) fn deliver_ticket(
        &self,
        source: &Source,
        context: &Context<'_>,
        state: &State,
        (proof, sharing): (ContentDigest, NonZeroU64),
        preview: bool,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<Poll<()>, PortError> {
        let context = context.installed()?;
        if context.source_epoch != Some(source.instance.coordinator.epoch) {
            return Err(PortError::Revoked);
        }
        let grant = context.device_grant.ok_or(HostError::Revoked)?;
        let binding = digest(&(source.profile.as_str(), source.identity, context.catalog))?;
        let enrollment = state
            .clients
            .get(&context.identity.slot()?)
            .filter(|row| {
                row.revision == sharing
                    && row.stands(&context, binding, grant.0, grant.1)
                    && row.access.admits(&Request::RescanStatus { proof })
            })
            .ok_or(HostError::Revoked)?;
        let target = approved_target(enrollment, state, &context)?;
        let key = owner_key(source, &context, grant, sharing)?;
        if preview {
            require_capture(source, context.catalog)?;
        }
        let tickets = match self.tickets.try_lock() {
            Ok(tickets) => tickets,
            Err(TryLockError::WouldBlock) => return Ok(Poll::Pending),
            Err(TryLockError::Poisoned(_)) => return Err(PortError::Revoked),
        };
        let destination = chat_model::destination(source, context.catalog)?;
        let now = Timestamp::now();
        if now >= grant.1.min(target.until).min(enrollment.expires_at)
            || !tickets.get(&key).is_some_and(|entry| {
                entry.live(now)
                    && matches!(entry.phase, Phase::Preview) == preview
                    && entry.proof == proof
                    && entry.destination == destination
                    && Some(&entry.space) == target.space.as_ref()
                    && entry.expected == target.selection
            })
        {
            return Err(PortError::Revoked);
        }
        transmit().map(Poll::Ready)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn request(
        self: &Arc<Self>,
        source: &Source,
        context: &Installed<'_, '_>,
        enrollment: &Enrollment,
        state: &State,
        action: &Request,
        deadline: &mut Timestamp,
        current: &dyn Fn() -> Result<(), HostError>,
    ) -> Result<ResultView, HostError> {
        if matches!(
            action,
            Request::PreviewRescan { .. } | Request::Rescan { .. }
        ) {
            require_capture(source, context.catalog)?;
        }
        let target = approved_target(enrollment, state, context)?;
        let space = target.space.ok_or(HostError::Revoked)?;
        let grant = context.device_grant.ok_or(HostError::Revoked)?;
        let key = owner_key(source, context, grant, enrollment.revision)?;
        let destination = chat_model::destination(source, context.catalog)?;
        *deadline = (*deadline).min(target.until);
        let now = Timestamp::now();
        if now >= *deadline {
            return Err(HostError::Revoked);
        }
        let mut tickets = self.tickets.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => HostError::Busy("Memory review in progress".into()),
            TryLockError::Poisoned(_) => unavailable(),
        })?;
        tickets.retain(|_, entry| entry.live(now));
        current()?;
        let proof = match action {
            Request::PreviewRescan {
                space: chosen,
                expected,
            } => {
                if *chosen != space || *expected != target.selection {
                    return Err(HostError::Revoked);
                }
                if tickets
                    .get(&key)
                    .is_some_and(|entry| matches!(entry.phase, Phase::Running { .. }))
                    || (!tickets.contains_key(&key) && tickets.len() >= MAX_TICKETS)
                {
                    return Err(HostError::Busy("Memory review in progress".into()));
                }
                let mut nonce = [0; 32];
                getrandom::fill(&mut nonce).map_err(|_| unavailable())?;
                let proof = ContentDigest::of(&nonce);
                tickets.insert(
                    key,
                    Ticket {
                        proof,
                        destination: destination.clone(),
                        space: space.clone(),
                        expected: *expected,
                        expires: *deadline,
                        phase: Phase::Preview,
                    },
                );
                return Ok(ResultView::RescanPreview {
                    space,
                    expected: *expected,
                    provider: destination.provider,
                    model: destination.model,
                    origin: destination.origin,
                    proof,
                });
            }
            Request::Rescan {
                proof,
                space: chosen,
                expected,
            } => {
                if *chosen != space || *expected != target.selection {
                    return Ok(ResultView::Conflict {
                        current_revision: Some(target.selection),
                    });
                }
                *proof
            }
            Request::RescanStatus { proof } => *proof,
            _ => return Err(HostError::Revoked),
        };
        let ticket = tickets
            .get_mut(&key)
            .filter(|entry| {
                entry.proof == proof
                    && entry.destination == destination
                    && entry.space == space
                    && entry.expected == target.selection
            })
            .ok_or(HostError::Revoked)?;
        if matches!(action, Request::Rescan { .. }) && matches!(ticket.phase, Phase::Preview) {
            let handle = Handle::try_current().map_err(|_| unavailable())?;
            let started = Instant::now();
            let job = Arc::new(Job {
                source: source.clone(),
                record: context.catalog.clone(),
                member: context.member.clone(),
                grant,
                sharing: enrollment.revision,
                space,
                expected: target.selection,
                destination,
                proof,
                started,
                until: grant.1.min(enrollment.expires_at).min(target.until),
            });
            ticket.phase = Phase::Running { started };
            ticket.expires = job.until;
            let reviews = Arc::clone(self);
            // Do not wait, resolve credentials, or call a model under the
            // delivery locks. The job obtains independent live authority.
            handle.clone().spawn_blocking(move || {
                let report = job.run(handle).ok();
                if let Ok(mut tickets) = reviews.tickets.lock()
                    && let Some(entry) = tickets.get_mut(&key)
                    && entry.proof == proof
                {
                    entry.phase = Phase::Finished(report);
                    if let Ok(end) =
                        Timestamp::now().checked_add(jiff::SignedDuration::from_secs(300))
                    {
                        entry.expires = entry.expires.min(end);
                    }
                }
            });
        }
        ticket.result()
    }
}

struct Job {
    source: Source,
    member: VerifiedUserMembership,
    record: PersonalUiaRecord,
    grant: (NonZeroU64, Timestamp),
    sharing: NonZeroU64,
    space: String,
    expected: u64,
    destination: Destination,
    proof: ContentDigest,
    started: Instant,
    until: Timestamp,
}

impl Job {
    /// The one-shot ticket is scoped to the exact processor and hosted
    /// destination. The shared processing rule still has the last word.
    fn allow_processor(&self, state: &State) -> Result<(), HostError> {
        use harw_memory::routing::{
            MemoryProcessingMode, MemorySpaceRef, MemoryStorageScope, ProcessorDestination,
            RemoteProcessingAuthority, RemoteProcessor, validate_memory_processing,
        };
        use harw_runtime::personal_recall::PersonalFactNamespace;

        let scope = state.kind(&self.space)?;
        if scope != MemoryStorageScope::PersonalCloud {
            return Err(HostError::Revoked);
        }
        let route = self.record.model_route.as_ref().ok_or(HostError::Revoked)?;
        let binding = self.destination.binding.to_string();
        let model = RemoteProcessor {
            route: &binding,
            provider: &route.provider,
            model: &route.model,
        };
        let mount = PersonalFactNamespace::from_instance(&self.record.instance);
        let id = digest(&("uia-space-id/v1", &state.namespace, &self.space))?.to_string();
        let source = MemorySpaceRef {
            owner: &mount.owner,
            space: &id,
            scope,
            storage_node: self.record.coordinator_node.as_str(),
        };
        let approved =
            RemoteProcessingAuthority::from_verified_route(source, source.storage_node, model);
        validate_memory_processing(
            source,
            source.storage_node,
            MemoryProcessingMode::PermitAuthorizedRemoteInference,
            ProcessorDestination::RemoteInference(model),
            Some(&approved),
        )
        .map_err(|_| HostError::Revoked)
    }

    fn current(&self) -> Result<(), HostError> {
        if self.started.elapsed() >= RUN_LIFETIME || Timestamp::now() >= self.until {
            return Err(HostError::Revoked);
        }
        provider::current(&self.source, &self.record, &self.member)
    }

    fn run(self: Arc<Self>, handle: Handle) -> Result<Counts, HostError> {
        self.current()?;
        let target = Arc::new(
            Target::open_mounted(
                &self.source.home,
                &self.member.device,
                &self.source.instance,
            )
            .map_err(|_| HostError::Revoked)?,
        );
        if target.member() != &self.member || target.record() != &self.record {
            return Err(HostError::Revoked);
        }
        let (collected, _) = self.visit(&target, None, None)?;
        let collected = Arc::new(collected);
        if collected.proposals.is_empty() {
            return Ok(Counts {
                scanned: collected.scanned,
                skipped: collected.skipped,
                limited: collected.limited,
                existing: collected.existing,
                ..Counts::default()
            });
        }
        let current = {
            let job = Arc::clone(&self);
            let target = Arc::clone(&target);
            let collected = Arc::clone(&collected);
            Arc::new(move || job.visit(&target, Some(&collected), None).is_ok())
        };
        let excerpts = Zeroizing::new(
            collected
                .proposals
                .iter()
                .map(|proposal| proposal.text.clone())
                .collect::<Vec<_>>(),
        );
        let chosen = handle.block_on(chat_model::select(
            &self.source,
            &target,
            &self.destination,
            &excerpts,
            current,
            self.proof,
        ))?;
        let (_, counts) = self.visit(&target, Some(&collected), Some(&chosen))?;
        Ok(counts)
    }

    /// Take a fresh view at admission, before the call and at publication.
    /// No grant, catalog or memory lock survives across the model call.
    fn visit(
        &self,
        target: &Target,
        previous: Option<&Collected>,
        publish: Option<&[usize]>,
    ) -> Result<(Collected, Counts), HostError> {
        // A status read briefly shares the memory directory. A collision on
        // opening that directory is known to precede every possible write.
        // Drop the surrounding authority guards before waiting and recheck
        // everything. Never retry a model call or an uncertain commit.
        let mut delays = [25, 50, 100, 200].into_iter();
        loop {
            let mut contention = false;
            let result = self.visit_once(target, previous, publish, &mut contention);
            if !contention {
                return result;
            }
            let Some(delay) = delays.next() else {
                return result;
            };
            std::thread::sleep(Duration::from_millis(delay));
        }
    }

    fn visit_once(
        &self,
        target: &Target,
        previous: Option<&Collected>,
        publish: Option<&[usize]>,
        contention: &mut bool,
    ) -> Result<(Collected, Counts), HostError> {
        self.current()?;
        target.with_current_work_directory_at_live_epoch(|directory, catalog, record, epoch| {
            if record != &self.record
                || self.source.instance.coordinator.epoch != epoch
                || !catalog.policy(record)?.settings.memory_capture
                || chat_model::destination(&self.source, record)? != self.destination
            {
                return Err(HostError::Revoked);
            }
            catalog.require_new_work(record)?;
            let grant = target.current_send_grant()?;
            if self.grant != (grant.revision, grant.expires_at) {
                return Err(HostError::Revoked);
            }
            let access = target.memory_session_access(epoch, &grant)?;
            let root = transcript_root(&self.source.home, &self.source.remote)?;
            let sessions = Sessions {
                records: RecordStore::new(&self.source.remote.join("host")),
                transcripts: &root,
                epoch: Some(epoch.get()),
                tenant: &self.member.tenant,
                own: review_conversations(&open_private(&self.source.remote)?, catalog)?,
            };
            let current = || {
                self.current()?;
                if target.memory_session_access(epoch, &grant)? != access {
                    return Err(HostError::Revoked);
                }
                Ok(())
            };
            let context = provider::device_context(&self.source, record, &self.member, self.grant);
            let namespace = Namespace::new(record, &self.member, Mode::Hosted)?;
            let binding = digest(&(self.source.profile.as_str(), self.source.identity, record))?;
            target.with_current_recall_grant(&grant, || {
                let mut store = store::Store::existing(directory, &namespace, publish.is_some())
                    .inspect_err(|error| {
                        *contention = publish.is_some() && matches!(error, HostError::Busy(_));
                    })?;
                let mut state = store.read()?;
                let enrollment = state
                    .clients
                    .get(&context.identity.slot()?)
                    .filter(|row| {
                        row.stands(&context, binding, self.grant.0, self.grant.1)
                            && row.revision == self.sharing
                    })
                    .ok_or(HostError::Revoked)?;
                let write = approved_target(enrollment, &state, &context)?;
                if write.space.as_deref() != Some(&self.space) || write.selection != self.expected {
                    return Err(HostError::Revoked);
                }
                self.allow_processor(&state)?;
                let sessions = access.as_ref().map(|granted| (&sessions, granted));
                let known = |text: &str| {
                    learning::review_id(&context, &state, &self.space, text).map(|id| id.is_none())
                };
                let collected = chat_sources::collect(
                    &self.source,
                    record,
                    &self.member,
                    sessions,
                    &known,
                    &current,
                )?;
                if let Some(prior) = previous {
                    prior.require_same(&collected)?;
                }
                let mut counts = Counts {
                    scanned: collected.scanned,
                    skipped: collected.skipped,
                    limited: collected.limited,
                    existing: collected.existing,
                    ..Counts::default()
                };
                if let Some(selected) = publish {
                    let mut evidence = Vec::new();
                    for &index in selected {
                        let proposal = collected.proposals.get(index).ok_or(HostError::Revoked)?;
                        match learning::stage_review(
                            &context,
                            &mut state,
                            &write,
                            &proposal.text,
                            &proposal.source,
                        )? {
                            learning::Kept::Waiting => {
                                counts.added += 1;
                                evidence.push(proposal.evidence);
                            }
                            learning::Kept::Duplicate => counts.existing += 1,
                            learning::Kept::Closed => return Err(HostError::Revoked),
                            learning::Kept::NoRoom | learning::Kept::Screened => {
                                counts.limited = true
                            }
                        }
                    }
                    if !evidence.is_empty() {
                        // Only the frozen owner selection can contribute a row.
                        // Recheck its evidence inside the final commit callback.
                        let sources = selected
                            .iter()
                            .take(24)
                            .map(|&index| {
                                collected
                                    .proposals
                                    .get(index)
                                    .map(|proposal| proposal.source.clone())
                                    .ok_or(HostError::Revoked)
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        let next = mutations::increment(state.revision)?;
                        let receipt = digest(&(
                            "uia-chat-review/v1",
                            &namespace,
                            &context.identity,
                            next,
                            evidence,
                        ))?;
                        state.settle_candidate(
                            receipt.to_string(),
                            receipt,
                            next,
                            NonZeroU64::MIN,
                            store.head(),
                        )?;
                        store.commit(&state, self.until.min(write.until), || {
                            chat_sources::require_page(&self.source, &context, &sources)?;
                            current()?;
                            if chat_model::destination(&self.source, record)? != self.destination {
                                return Err(HostError::Revoked);
                            }
                            Ok(())
                        })?;
                    }
                }
                store.current()?;
                current()?;
                Ok((collected, counts))
            })
        })
    }
}

#[cfg(test)]
mod tests;
