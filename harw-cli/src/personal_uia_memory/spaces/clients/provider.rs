//! The host holds the authenticated connection, membership, device grant,
//! coordinator epoch and catalog guards. The store guard serializes access
//! to the device enrollment, selection, individual grants and facts.

use std::{collections::HashMap, sync::Arc, task::Poll};

use super::*;
use crate::{
    personal_uia_grant::require_delegate_owner,
    personal_uia_memory::read_fact_body,
    personal_uia_workbench::setup::{Source, identity},
};
use harw_protocol::{PortError, uia::AssistantInstanceRef};
use harw_session_host::{
    AssistantAdmission, AssistantMemoryProvider, AssistantNotebookWitness, SessionHost,
};

struct Fleet {
    sources: HashMap<AssistantInstanceRef, Source>,
    scans: Arc<rescan::Reviews>,
}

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
    // Best effort. An entry past its end is refused in any case, and a store
    // in use or not yet readable must not keep the administration away.
    let removed: usize = sources
        .values()
        .filter_map(|source| settings::maintain(source).ok())
        .sum();
    if removed != 0 {
        tracing::info!(removed, "Personal UIA memory entries reached their end");
    }
    host.install_persistent_uia_memory(Arc::new(Fleet {
        sources,
        scans: Arc::default(),
    }))
}

pub(super) fn current(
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

pub(super) fn device_context<'a>(
    source: &'a Source,
    record: &'a PersonalUiaRecord,
    member: &'a VerifiedUserMembership,
    grant: (NonZeroU64, Timestamp),
) -> Context<'a> {
    Context {
        home: &source.home,
        instance: &source.directory,
        owner: MemoryOwner::Installed {
            catalog: record,
            member,
        },
        identity: Identity::from_member(member),
        send: None,
        device_grant: Some(grant),
        processor: None,
        source_epoch: Some(source.instance.coordinator.epoch),
        now: Timestamp::now(),
    }
}

/// Read the store under the live release of this device. This never creates a
/// store.
fn enrolled<T>(
    source: &Source,
    context: &Context<'_>,
    record: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    grant: (NonZeroU64, Timestamp),
    read: impl FnOnce(&Enrollment, &State) -> T,
) -> Result<T, HostError> {
    let binding = digest(&(source.profile.as_str(), source.identity, record))?;
    let namespace = Namespace::new(record, member, Mode::Hosted)?;
    let mut store = store::Store::existing(context.instance, &namespace, false)?;
    let state = store.read()?;
    let enrollment = state
        .clients
        .get(&context.identity.slot()?)
        .ok_or(HostError::Revoked)?;
    if context.now >= grant.1 || !enrollment.stands(context, binding, grant.0, grant.1) {
        return Err(HostError::Revoked);
    }
    let found = read(enrollment, &state);
    store.current()?;
    Ok(found)
}

/// Preview or write one new fact from a note for the released device itself.
/// Its release must allow saving in this space. The write destination and its
/// grant stay required, as for the local command. The confirmation covers the
/// store of the preview, so a release that ends in between makes it invalid.
#[allow(clippy::too_many_arguments)]
pub(crate) fn promote_note_for(
    source: &Source,
    record: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    grant: (NonZeroU64, Timestamp),
    (space, fact): (&str, &str),
    body: &str,
    mutation: &str,
    confirm: Option<&str>,
    attached: &dyn Fn() -> bool,
) -> Result<Value, HostError> {
    let recheck = || {
        current(source, record, member)?;
        if !attached() {
            return Err(HostError::Revoked);
        }
        Ok(())
    };
    recheck()?;
    let context = device_context(source, record, member, grant);
    if !enrolled(source, &context, record, member, grant, |row, _| {
        row.saves() && row.includes(space)
    })? {
        return Err(HostError::Revoked);
    }
    let args = super::super::mutations::promotion(space, fact, mutation, confirm);
    let body = read_fact_body(body.as_bytes()).map_err(HostError::Denied)?;
    let scope = digest(&(source.profile.as_str(), source.identity, record))?;
    super::super::execute(
        &context,
        &Namespace::new(record, member, Mode::Hosted)?,
        &args,
        Some(body.as_str()),
        scope,
        recheck,
    )
}

/// Whether the release of this device shows this fact now.
pub(crate) fn fact_shown(
    source: &Source,
    record: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    grant: (NonZeroU64, Timestamp),
    (space, fact): (&str, &str),
) -> Result<bool, HostError> {
    current(source, record, member)?;
    let context = device_context(source, record, member, grant);
    let selector = RecordSelector {
        space: space.to_owned(),
        fact: fact.to_owned(),
    };
    enrolled(source, &context, record, member, grant, |row, state| {
        let mut until = grant.1;
        row.row(state, &context, &selector, &mut until).is_ok()
    })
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
        let source = self
            .sources
            .get(admission.instance())
            .ok_or(HostError::Revoked)?;
        let member = admission.member();
        let context = Context {
            home: &source.home,
            instance: &source.directory,
            owner: MemoryOwner::Installed {
                catalog: record,
                member,
            },
            identity: Identity::from_member(member),
            send: None,
            device_grant: Some((admission.grant_revision(), admission.expires_at())),
            processor: None,
            source_epoch: Some(admission.instance().coordinator.epoch),
            now: Timestamp::now(),
        };
        let binding = digest(&(source.profile.as_str(), source.identity, record))?;
        let (reply, snapshot) = dispatch(
            &context,
            binding,
            admission.expires_at(),
            request,
            Some((source, &self.scans)),
            || {
                current(source, record, member)?;
                if !attached() {
                    return Err(HostError::Revoked);
                }
                Ok(())
            },
        )?;
        let witness = Witness {
            source: source.clone(),
            member: member.clone(),
            record: record.clone(),
            snapshot,
            device_grant: context.device_grant,
            deadline: reply.expires_at,
            pending: match &reply.result {
                ResultView::RescanPreview { proof, .. } | ResultView::RescanPending { proof } => {
                    Some(Pending {
                        broad: false,
                        preview: matches!(&reply.result, ResultView::RescanPreview { .. }),
                        reviews: Arc::clone(&self.scans),
                        proof: *proof,
                        sharing: reply.sharing_revision,
                    })
                }
                ResultView::BroadRescanPreview { proof, .. }
                | ResultView::BroadRescanPending { proof, .. } => Some(Pending {
                    broad: true,
                    preview: matches!(&reply.result, ResultView::BroadRescanPreview { .. }),
                    reviews: Arc::clone(&self.scans),
                    proof: *proof,
                    sharing: reply.sharing_revision,
                }),
                _ => None,
            },
        };
        Ok((reply, Box::new(witness)))
    }
}

pub(super) struct Snapshot {
    /// External chat evidence for just the drafts in this frame.
    pub(super) reviewed: Vec<learning::ReviewSource>,
    pub(super) scope: ContentDigest,
    pub(super) projects: Vec<project::Project>,
    /// State of the store shared between assistants, if the reply shows it.
    pub(super) shared: Option<ContentDigest>,
    pub(super) expiry: Timestamp,
}

impl Enrollment {
    /// A share can last until the device grant ends. Every reply keeps a
    /// deadline of its own, also for older clients.
    pub(super) fn deadline(
        &self,
        context: &Context<'_>,
        until: Timestamp,
    ) -> Result<Timestamp, HostError> {
        Ok(self.expires_at.min(until).min(
            context
                .now
                .checked_add(super::super::super::MAX_TTL)
                .map_err(|_| unavailable())?,
        ))
    }

    pub(super) fn reply(
        &self,
        context: &Context<'_>,
        request: &AssistantMemoryRequest,
        deadline: Timestamp,
        partial: bool,
        result: ResultView,
    ) -> AssistantMemoryReply {
        AssistantMemoryReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: self.revision,
            checked_at: context.now,
            expires_at: deadline,
            access: self.access,
            writable: self.access.writable(),
            partial,
            result,
        }
    }
}

#[cfg(test)]
pub(super) fn review(
    context: &Context<'_>,
    binding: ContentDigest,
    until: Timestamp,
    request: &AssistantMemoryRequest,
    recheck: impl Fn() -> Result<(), HostError>,
) -> Result<(AssistantMemoryReply, Snapshot), HostError> {
    dispatch(context, binding, until, request, None, recheck)
}

fn dispatch(
    context: &Context<'_>,
    binding: ContentDigest,
    until: Timestamp,
    request: &AssistantMemoryRequest,
    scans: Option<(&Source, &Arc<rescan::Reviews>)>,
    recheck: impl Fn() -> Result<(), HostError>,
) -> Result<(AssistantMemoryReply, Snapshot), HostError> {
    let context = &context.installed()?;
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
    // An action on the shared spaces only reads this store.
    // Rescan admission only changes the in-memory ticket. A separate worker
    // acquires its own write lock after inference and a fresh authority check.
    let exclusive = request.action.writes()
        && !request.action.manages_shared()
        && !request.action.requires_rescan();
    let mut store = store::Store::existing(context.instance, &namespace, exclusive)?;
    let mut state = store.read()?;
    let mut enrollment = state
        .clients
        .get(&context.identity.slot()?)
        .cloned()
        .ok_or(HostError::Revoked)?;
    // The epoch of the request is the one of the context, checked above.
    if !enrollment.stands(context, binding, request.grant_revision, until)
        || request
            .sharing_revision
            .is_some_and(|revision| revision != enrollment.revision)
        || !enrollment.access.admits(&request.action)
    {
        return Err(HostError::Revoked);
    }
    if let Request::Shared { action } = &request.action {
        return enrollment.review_shared(context, until, request, action, digest(&state)?, || {
            store.current()?;
            recheck()
        });
    }
    if let Request::Rights { action } = &request.action {
        return enrollment.review_rights(context, until, request, action, store, state, recheck);
    }
    if let Request::Release { action } = &request.action {
        return enrollment.review_release(context, until, request, action, store, state, recheck);
    }
    let partial = enrollment.narrow_projects(&state, context, &request.action)
        || enrollment.hides_selection(&state, context, &request.action);
    if enrollment.spaces.is_empty() && enrollment.projects.is_empty() {
        return Err(HostError::Revoked);
    }
    let mut deadline = enrollment.deadline(context, until)?;
    let check_source = |origin: &learning::ReviewSource| {
        let (source, _) = scans.ok_or(HostError::Revoked)?;
        chat_sources::require_current(source, context, origin)
    };
    let mut review = candidates::ReviewGuard::new(&check_source);
    let (result, commit) = if request.action.requires_rescan() {
        let (source, scans) = scans.ok_or(HostError::Revoked)?;
        if partial {
            return Err(HostError::Revoked);
        }
        store.current()?;
        recheck()?;
        (
            scans.request(
                source,
                context,
                &enrollment,
                &state,
                &request.action,
                &mut deadline,
                &recheck,
            )?,
            false,
        )
    } else if request.action.writes() {
        enrollment.stage(
            context,
            &mut state,
            request,
            store.head(),
            &mut deadline,
            &review,
        )?
    } else {
        (
            enrollment.project(&state, context, &request.action, &mut deadline, &mut review)?,
            false,
        )
    };
    // The snapshot below describes exactly what is committed.
    if commit {
        state.expire(context.now)?;
        state.expire_candidates(context.now);
    }
    let reply = enrollment.reply(context, request, deadline, partial, result);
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
        reviewed: std::mem::take(&mut review.shown),
        scope: digest(&state)?,
        projects: enrollment.projects,
        shared: None,
        expiry: enrollment.expires_at,
    };
    if commit {
        store.commit(&state, deadline, || {
            review.recheck()?;
            recheck()
        })?;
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
    /// The delivery guard rechecks this exact grant before each frame.
    device_grant: Option<(NonZeroU64, Timestamp)>,
    deadline: Timestamp,
    pending: Option<Pending>,
}

struct Pending {
    broad: bool,
    preview: bool,
    reviews: Arc<rescan::Reviews>,
    proof: ContentDigest,
    sharing: NonZeroU64,
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        match self.poll_while_current(transmit)? {
            Poll::Ready(()) => Ok(()),
            Poll::Pending => Err(PortError::Revoked),
        }
    }

    fn poll_while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<Poll<()>, PortError> {
        let namespace = Namespace::new(&self.record, &self.member, Mode::Hosted)
            .map_err(|_| PortError::Revoked)?;
        let context = Context {
            home: &self.source.home,
            instance: &self.source.directory,
            owner: MemoryOwner::Installed {
                catalog: &self.record,
                member: &self.member,
            },
            identity: Identity::from_member(&self.member),
            send: None,
            device_grant: self.device_grant,
            processor: None,
            source_epoch: Some(self.source.instance.coordinator.epoch),
            now: Timestamp::now(),
        };
        release_with_pending(
            &context,
            &namespace,
            &self.snapshot,
            self.deadline,
            || {
                current(&self.source, &self.record, &self.member)?;
                chat_sources::require_page(&self.source, &context, &self.snapshot.reviewed)
            },
            transmit,
            self.pending.as_ref().map(|pending| (pending, &self.source)),
        )
    }
}

/// Any intervening mutation, including a revoke-and-regrant, invalidates the
/// prepared projection. Keep the shared store lock through frame publication.
#[cfg(test)]
pub(super) fn release(
    context: &Context<'_>,
    namespace: &Namespace,
    snapshot: &Snapshot,
    deadline: Timestamp,
    recheck: impl FnOnce() -> Result<(), HostError>,
    transmit: &mut dyn FnMut() -> Result<(), PortError>,
) -> Result<(), PortError> {
    match release_with_pending(
        context, namespace, snapshot, deadline, recheck, transmit, None,
    )? {
        Poll::Ready(()) => Ok(()),
        Poll::Pending => Err(PortError::Revoked),
    }
}

fn release_with_pending(
    context: &Context<'_>,
    namespace: &Namespace,
    snapshot: &Snapshot,
    deadline: Timestamp,
    recheck: impl FnOnce() -> Result<(), HostError>,
    transmit: &mut dyn FnMut() -> Result<(), PortError>,
    pending: Option<(&Pending, &Source)>,
) -> Result<Poll<()>, PortError> {
    if Timestamp::now() >= deadline {
        return Err(PortError::Revoked);
    }
    let mut store = match store::Store::existing(context.instance, namespace, false) {
        Ok(store) => store,
        Err(HostError::Busy(_)) if pending.is_some() && Timestamp::now() < deadline => {
            return Ok(Poll::Pending);
        }
        Err(_) => return Err(PortError::Revoked),
    };
    let state = store.read().map_err(|_| PortError::Revoked)?;
    if pending.is_none_or(|(ticket, _)| ticket.preview)
        && digest(&state).map_err(|_| PortError::Revoked)? != snapshot.scope
    {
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
    // Keep the second store locked for reading until the frame is out.
    let remote = crate::session_serve_remote::remote_state_dir(context.home);
    let root = snapshot
        .shared
        .map(|_| shared::root(&remote.map_err(|_| HostError::Revoked)?))
        .transpose()
        .map_err(|_| PortError::Revoked)?;
    let own = context.installed().map_err(|_| PortError::Revoked)?;
    let shared_namespace =
        Namespace::shared(own.catalog, own.member).map_err(|_| PortError::Revoked)?;
    let assistants = root
        .as_ref()
        .map(|root| {
            let mut store = store::Store::open(root, &shared_namespace, false)?;
            let current = digest(&store.read()?)?;
            Ok::<_, HostError>((store, current))
        })
        .transpose()
        .map_err(|_| PortError::Revoked)?;
    if assistants.as_ref().map(|(_, current)| *current) != snapshot.shared {
        return Err(PortError::Revoked);
    }
    let mut publish = || {
        store.current().map_err(|_| PortError::Revoked)?;
        if Timestamp::now() >= deadline {
            return Err(PortError::Revoked);
        }
        transmit()
    };
    if let Some((pending, source)) = pending {
        pending.reviews.deliver_ticket(
            source,
            context,
            &state,
            (pending.proof, pending.sharing),
            (pending.broad, pending.preview),
            &mut publish,
        )
    } else {
        publish().map(Poll::Ready)
    }
}

#[cfg(test)]
mod delivery_tests {
    use harw_protocol::uia::CoordinatorRef;

    use super::*;
    use crate::personal_uia_memory::spaces::tests::Fixture;

    #[test]
    fn an_exclusive_commit_defers_only_a_pending_rescan_before_transmit()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = Fixture::new(Mode::Hosted)?;
        fixture.create("a")?;
        let context = fixture.context(true);
        let namespace = fixture.namespace()?;
        let record = context.record();
        let source = Source {
            home: context.home.to_path_buf(),
            remote: context.home.to_path_buf(),
            profile: harw_home::active_profile_name(context.home),
            identity: identity(context.instance)?,
            instance: AssistantInstanceRef {
                key: record.instance.clone(),
                coordinator: CoordinatorRef {
                    node: record.coordinator_node.clone(),
                    key_fingerprint: record.coordinator_key,
                    epoch: context.source_epoch.ok_or("fixture epoch")?,
                },
            },
            directory: Arc::new(context.instance.try_clone()?),
        };
        let snapshot = Snapshot {
            reviewed: Vec::new(),
            scope: digest(&fixture.state()?)?,
            projects: Vec::new(),
            shared: None,
            expiry: Timestamp::MAX,
        };
        let pending = Pending {
            broad: false,
            preview: false,
            reviews: Arc::default(),
            proof: ContentDigest::of(b"test proof without a ticket"),
            sharing: NonZeroU64::MIN,
        };
        let rechecked = std::cell::Cell::new(false);
        let check = |pending, deadline| {
            release_with_pending(
                &context,
                &namespace,
                &snapshot,
                deadline,
                || {
                    rechecked.set(true);
                    Ok(())
                },
                &mut || panic!("a response without a ticket must never transmit"),
                pending,
            )
        };

        let writing = store::Store::existing(context.instance, &namespace, true)?;
        assert_eq!(
            check(Some((&pending, &source)), Timestamp::MAX),
            Ok(Poll::Pending)
        );
        assert_eq!(check(None, Timestamp::MAX), Err(PortError::Revoked));
        assert_eq!(
            check(Some((&pending, &source)), Timestamp::UNIX_EPOCH),
            Err(PortError::Revoked)
        );
        assert!(!rechecked.get());

        drop(writing);
        assert_eq!(
            check(Some((&pending, &source)), Timestamp::MAX),
            Err(PortError::Revoked)
        );
        assert!(rechecked.get());
        Ok(())
    }
}
