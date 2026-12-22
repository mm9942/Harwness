//! Trusted hosted access. There is deliberately no mode parameter on the
//! gateway. Validate the entire selection before opening even the first body.
//! A name of an own space always means that space. Only another name can mean
//! a space that the owner shares between assistants.

use harw_memory::{
    learning_gate::looks_like_instruction,
    routing::{
        MemoryProcessingMode, MemorySpaceRef, MemoryStorageScope, ProcessorDestination,
        RemoteProcessingAuthority, RemoteProcessor,
        federation::{self, AuthorizedEvidence},
        validate_memory_processing,
    },
};
use harw_runtime::personal_recall::PersonalFactNamespace;
use harw_session_host::AssistantAdmission;

use super::super::RecallDirectory;
use super::*;

pub(crate) struct SpaceSelection(Vec<RecordSelector>);

pub(super) struct Destination<'a> {
    pub right: Right,
    pub send_revision: NonZeroU64,
    pub send_expiry: Timestamp,
    pub processor: &'a str,
}

#[derive(Serialize)]
struct Admission {
    selector: RecordSelector,
    record_revision: NonZeroU64,
    digest: ContentDigest,
    read_revision: NonZeroU64,
    disclosure_revision: NonZeroU64,
    deadline: Timestamp,
}

impl SpaceSelection {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        RecordSelector::selection(text).map(Self)
    }

    /// The caller holds the sender gate. Withhold all metadata on denial. A
    /// preparation, HTTP check and reply commit see the same exact bindings.
    /// Both stores stay locked for reading until the effect ends.
    pub(crate) fn with_authorized<T>(
        &self,
        location: (&Path, &RecallDirectory),
        catalog: &PersonalUiaRecord,
        admission: &AssistantAdmission,
        processor: &str,
        expected: Option<ContentDigest>,
        effect: impl FnOnce(Vec<AuthorizedEvidence>, ContentDigest, Timestamp) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let (home, directory) = location;
        if catalog.instance != admission.instance().key
            || !catalog.is_active()
            || !catalog
                .lifecycle
                .visible_at(admission.instance().coordinator.epoch)
        {
            return Err(unavailable());
        }
        directory.require_current()?;
        let member = admission.member();
        let remote =
            crate::session_serve_remote::remote_state_dir(home).map_err(|_| HostError::Revoked)?;
        require_owner(&remote, member)?;
        let context = Context {
            home,
            instance: directory.instance_handle(),
            catalog,
            member,
            identity: Identity::from_member(member),
            send: None,
            device_grant: Some((admission.grant_revision(), admission.expires_at())),
            processor: Some(processor),
            source_epoch: None,
            now: Timestamp::now(),
        };
        let destination = Destination {
            right: Right::Inference,
            send_revision: admission.grant_revision(),
            send_expiry: admission.expires_at(),
            processor,
        };
        let namespace = Namespace::new(catalog, member, Mode::Hosted)?;
        let mut store = store::Store::open(context.instance, &namespace, false)?;
        let state = store.read()?;
        let (own, others) = state.split_own(&self.0);
        let root = (!others.is_empty())
            .then(|| shared::root(&remote))
            .transpose()?;
        let shared_namespace = Namespace::shared(catalog, member)?;
        let shared = match &root {
            Some(root) if self.0.len() <= federation::MAX_SELECTION => {
                let context = shared::context(&context, root);
                shared::require_acting(&context)?;
                let mut store = store::Store::open(root, &shared_namespace, false)?;
                let state = store.read()?;
                let approval = state.authorize_shared(&context, processor, &others)?;
                Some((context, store, state, approval))
            }
            Some(_) => return Err(unavailable()),
            None => None,
        };
        let (proof, expires_at) = match &shared {
            None => state.authorize_all(&context, &destination, &self.0)?,
            Some((_, _, _, (shared_proof, deadline))) => {
                let own = if own.is_empty() {
                    None
                } else {
                    Some(state.authorize_all(&context, &destination, &own)?)
                };
                let proof = digest(&(
                    "uia-space-release-mixed/v1",
                    own.map(|(proof, _)| proof),
                    shared_proof,
                    &self.0,
                ))?;
                (
                    proof,
                    own.map_or(*deadline, |(_, until)| until.min(*deadline)),
                )
            }
        };
        if expected.is_some_and(|p| p != proof) {
            return Err(unavailable());
        }
        let mount = PersonalFactNamespace::from_instance(&catalog.instance);
        let mut hits = Vec::with_capacity(self.0.len());
        for selector in &self.0 {
            let (state, context, scope) = match &shared {
                Some((context, _, shared, _)) if !state.spaces.contains_key(&selector.space) => {
                    (shared, context, MemoryStorageScope::Shared)
                }
                _ => (&state, &context, state.kind(&selector.space)?),
            };
            let (record, value) = state.live_record(selector)?;
            let body = state.open_body(context, selector)?;
            hits.push(AuthorizedEvidence {
                scope,
                namespace: mount.space.clone(),
                storage_node: catalog.coordinator_node.as_str().to_owned(),
                selector: selector.clone(),
                revision: record.revision,
                updated: record.updated,
                digest: value.digest,
                body: body.to_string(),
            });
        }
        store.current()?;
        if let Some((context, store, _, _)) = &shared {
            store.current()?;
            shared::require_root(&remote, context.instance)?;
        }
        directory.require_current()?;
        require_owner(&remote, member)?;
        if Timestamp::now() >= expires_at {
            return Err(unavailable());
        }
        effect(hits, proof, expires_at)
    }
}

impl State {
    /// An own space that is offline or not granted never falls through to a
    /// shared space of the same name.
    pub(super) fn split_own(
        &self,
        selected: &[RecordSelector],
    ) -> (Vec<RecordSelector>, Vec<RecordSelector>) {
        selected
            .iter()
            .cloned()
            .partition(|selector| self.spaces.contains_key(&selector.space))
    }

    pub(super) fn kind(&self, space: &str) -> Result<MemoryStorageScope, HostError> {
        if self.namespace.mode != Mode::Hosted {
            return Err(unavailable());
        }
        let space = self.online(space)?;
        Ok(if let Some(source) = &space.external {
            MemoryStorageScope::LegacyFacts(source.scope())
        } else if space.shared {
            MemoryStorageScope::Shared
        } else {
            MemoryStorageScope::PersonalCloud
        })
    }

    fn destination_right(
        &self,
        context: &Context<'_>,
        destination: &Destination<'_>,
        selector: &RecordSelector,
    ) -> Result<Admission, HostError> {
        if !matches!(destination.right, Right::Inference | Right::Outreach)
            || !context.catalog.is_active()
        {
            return Err(unavailable());
        }
        let (record, value, read, deadline) = self.read_right(context, selector)?;
        let scope = GrantScope::record(destination.right, selector);
        let grant = self.grant(context, &scope)?;
        let disclosure = grant.disclosure.as_ref().ok_or_else(unavailable)?;
        if grant.read_revision != Some(read.revision)
            || disclosure.fact_name != selector.fact
            || disclosure.fact_digest != value.digest
            || disclosure.revision != grant.revision
            || disclosure.expires_at != grant.expires_at
            || !disclosure.permits(
                context.catalog,
                context.member,
                destination.send_revision,
                destination.send_expiry,
                destination.processor,
                context.now,
            )
        {
            return Err(unavailable());
        }
        let mount = PersonalFactNamespace::from_instance(&context.catalog.instance);
        let model = context
            .catalog
            .model_route
            .as_ref()
            .ok_or_else(unavailable)?;
        let processor = RemoteProcessor {
            route: destination.processor,
            provider: &model.provider,
            model: &model.model,
        };
        let space_id = digest(&("uia-space-id/v1", &self.namespace, &selector.space))?.to_string();
        let source = MemorySpaceRef {
            owner: &mount.owner,
            space: &space_id,
            scope: self.kind(&selector.space)?,
            storage_node: context.catalog.coordinator_node.as_str(),
        };
        let allowed =
            RemoteProcessingAuthority::from_verified_route(source, source.storage_node, processor);
        validate_memory_processing(
            source,
            source.storage_node,
            MemoryProcessingMode::PermitAuthorizedRemoteInference,
            ProcessorDestination::RemoteInference(processor),
            Some(&allowed),
        )
        .map_err(|_| unavailable())?;
        Ok(Admission {
            selector: selector.clone(),
            record_revision: record.revision,
            digest: value.digest,
            read_revision: read.revision,
            disclosure_revision: grant.revision,
            deadline: deadline.min(grant.expires_at),
        })
    }

    pub(super) fn authorize_all(
        &self,
        context: &Context<'_>,
        destination: &Destination<'_>,
        selected: &[RecordSelector],
    ) -> Result<(ContentDigest, Timestamp), HostError> {
        if selected.is_empty()
            || selected.len() > harw_memory::routing::federation::MAX_SELECTION
            || self.namespace != Namespace::new(context.catalog, context.member, Mode::Hosted)?
        {
            return Err(unavailable());
        }
        let mut approvals = Vec::new();
        for selector in selected {
            approvals.push(self.destination_right(context, destination, selector)?);
            let (_, value) = self.live_record(selector)?;
            for origin in &value.origins {
                // Inference from a derivative requires each exact contributing
                // record to allow that processor and audience independently.
                if destination.right == Right::Outreach {
                    return Err(unavailable());
                }
                approvals.push(self.destination_right(context, destination, &origin.selector)?);
            }
        }
        let deadline = approvals
            .iter()
            .fold(destination.send_expiry, |d, a| d.min(a.deadline));
        let proof = digest(&(
            "uia-space-release/v1",
            &self.namespace,
            &context.identity,
            self.profile(&context.identity)?,
            destination.right,
            destination.send_revision,
            destination.send_expiry,
            destination.processor,
            approvals,
        ))?;
        Ok((proof, deadline))
    }
}

pub(super) fn eligible_for_outreach(text: &str) -> bool {
    let line = text.trim();
    !line.is_empty()
        && line.len() <= 512
        && !looks_like_instruction(line)
        && !line.chars().any(char::is_control)
        && !line.contains("://")
        && !line.contains('@')
}

/// For a separately approved, low-risk background topic only. The caller
/// holds current owner membership, catalog and epoch. Do not call this from
/// another send-grant callback. The effect must check the supplied deadline
/// at publication and must not wait on a network call while locks are held.
pub(crate) fn with_outreach_fact<T>(
    home: &Path,
    target: &Target,
    directory: &File,
    catalog: &PersonalUiaRecord,
    space: &str,
    fact: &str,
    effect: impl FnOnce(&str, u64, ContentDigest, Timestamp, NonZeroU64, &str) -> Result<T, HostError>,
) -> Result<T, HostError> {
    let selector = RecordSelector {
        space: space.to_owned(),
        fact: fact.to_owned(),
    };
    if !selector.valid()
        || target.record() != catalog
        || !catalog.is_active()
        || !crate::personal_uia_lifecycle::hosted_here(home, catalog)
    {
        return Err(unavailable());
    }
    let member = target.member();
    require_owner(target.remote_dir(), member)?;
    let namespace = Namespace::new(catalog, member, Mode::Hosted)?;
    let send = target.current_send_grant()?;
    target.with_current_recall_grant(&send, || {
        let processor = observation_processor(home, target, catalog)?;
        let context = Context {
            home,
            instance: directory,
            catalog,
            member,
            identity: Identity::from_member(member),
            send: Some(&send),
            device_grant: Some((send.revision, send.expires_at)),
            processor: Some(&processor),
            source_epoch: None,
            now: Timestamp::now(),
        };
        let destination = Destination {
            right: Right::Outreach,
            send_revision: send.revision,
            send_expiry: send.expires_at,
            processor: &processor,
        };
        let mut store = store::Store::open(directory, &namespace, false)?;
        let state = store.read()?;
        let approval = state.destination_right(&context, &destination, &selector)?;
        let (_, value) = state.live_record(&selector)?;
        if !value.origins.is_empty() {
            return Err(unavailable());
        }
        let text = state.open_body(&context, &selector)?;
        store.current()?;
        if !eligible_for_outreach(&text)
            || observation_processor(home, target, catalog)? != processor
            || Timestamp::now() >= approval.deadline
        {
            return Err(unavailable());
        }
        effect(
            &text,
            approval.record_revision.get(),
            approval.digest,
            approval.deadline,
            approval.disclosure_revision,
            &processor,
        )
    })
}

/// One remembered topic exactly as the outreach policy recorded it.
pub(crate) struct OutreachFact<'a> {
    pub space: &'a str,
    pub fact: &'a str,
    pub revision: u64,
    pub digest: ContentDigest,
    pub grant_revision: NonZeroU64,
    pub processor: &'a str,
}

/// Whether exactly this fact still has its read and outreach rights. Returns
/// only their end, never the text. The caller already holds the device grant
/// `send`, so this does not take it again.
pub(crate) fn outreach_fact_stands(
    home: &Path,
    remote: &Path,
    directory: &File,
    catalog: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    send: (NonZeroU64, Timestamp),
    fact: &OutreachFact<'_>,
) -> Result<Timestamp, HostError> {
    let selector = RecordSelector {
        space: fact.space.to_owned(),
        fact: fact.fact.to_owned(),
    };
    if !selector.valid()
        || !catalog.is_active()
        || !crate::personal_uia_lifecycle::hosted_here(home, catalog)
    {
        return Err(unavailable());
    }
    require_owner(remote, member)?;
    let namespace = Namespace::new(catalog, member, Mode::Hosted)?;
    let context = Context {
        home,
        instance: directory,
        catalog,
        member,
        identity: Identity::from_member(member),
        send: None,
        device_grant: Some(send),
        processor: Some(fact.processor),
        source_epoch: None,
        now: Timestamp::now(),
    };
    let destination = Destination {
        right: Right::Outreach,
        send_revision: send.0,
        send_expiry: send.1,
        processor: fact.processor,
    };
    let mut store = store::Store::open(directory, &namespace, false)?;
    let state = store.read()?;
    let approval = state.destination_right(&context, &destination, &selector)?;
    let (_, value) = state.live_record(&selector)?;
    store.current()?;
    let deadline = approval.deadline.min(send.1);
    if !value.origins.is_empty()
        || approval.record_revision.get() != fact.revision
        || approval.digest != fact.digest
        || approval.disclosure_revision != fact.grant_revision
        || Timestamp::now() >= deadline
    {
        return Err(unavailable());
    }
    Ok(deadline)
}
