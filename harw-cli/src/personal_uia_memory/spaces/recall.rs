//! Trusted hosted access. There is deliberately no mode parameter on the
//! gateway. Validate the entire selection before opening even the first body.
//! A name of an own space always means that space. Only another name can mean
//! a space that the owner shares between assistants.
//!
//! The host also chooses records by itself, if the canonical conversation is
//! pinned with automatic recall. Such a choice needs every right of a named
//! one and stands only as long as this exact pin. In a project with its own
//! memory it also needs the switches of that project.

use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use harw_home::{ProjectMemoryState, ResolvedHomeContext};
use harw_memory::{
    FactScope, FactStore, Origin,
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
use crate::{
    personal_uia_persona::learning::may_remember,
    personal_uia_topic_recall::{is_stop, same_word},
};

/// A search is part of answering, so it never holds a reply up for long.
const SEARCH_TIME: Duration = Duration::from_millis(500);
/// Shorter words name nothing.
const MIN_TERM_CHARS: usize = 3;

pub(crate) struct SpaceSelection {
    records: Vec<RecordSelector>,
    /// None if the message named the records.
    automatic: Option<Automatic>,
}

/// The pin under which the host chose the records, and what it missed.
struct Automatic {
    pin: u64,
    partial: bool,
    /// Checked again at every release. None outside such a project.
    filter: Option<OriginFilter>,
}

/// What a conversation of a project with its own memory may see of this store.
/// It only leaves records out and never adds a right.
struct OriginFilter {
    project: Arc<ResolvedHomeContext>,
    /// The most records that one message may take.
    hits: usize,
}

impl OriginFilter {
    /// Whether the project reads anything here now. This reads files only and
    /// takes no lock, so it may run under the gates of the writer.
    fn open(&self) -> bool {
        let memory = &self.project.memory;
        memory.state() == ProjectMemoryState::Isolated
            && (memory.reads().general || memory.reads().project_entries)
            && harw_runtime::recheck(&self.project).is_ok()
    }

    fn allows(&self, origin: &Origin) -> bool {
        harw_runtime::allows_fact_origin(&self.project.memory, origin)
    }

    /// General and project knowledge have no order between them, so every
    /// source of a derived record must be allowed.
    fn admits(&self, state: &State, context: &Context<'_>, selector: &RecordSelector) -> bool {
        let Ok((_, value)) = state.live_record(selector) else {
            return false;
        };
        if value.origins.is_empty() {
            return self.allows(&state.knowledge_origin(context, selector));
        }
        value.origins.iter().all(|source| {
            let origin = match state.live_record(&source.selector) {
                Ok((record, value))
                    if record.revision == source.revision
                        && value.digest == source.digest
                        && value.origins.is_empty() =>
                {
                    state.knowledge_origin(context, &source.selector)
                }
                _ => Origin::Unknown,
            };
            self.allows(&origin)
        })
    }
}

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

/// Check the assistant, its directory and the sending device for one release.
/// The caller holds the sender gate.
fn admitted<'a>(
    location: (&'a Path, &'a RecallDirectory),
    catalog: &'a PersonalUiaRecord,
    admission: &'a AssistantAdmission,
    processor: &'a str,
) -> Result<(PathBuf, Context<'a>, Destination<'a>), HostError> {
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
        owner: MemoryOwner::Installed { catalog, member },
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
    Ok((remote, context, destination))
}

/// What the canonical conversation may use now, for a setup question. Names
/// and states only.
pub(crate) struct SetupMemory {
    pub(crate) preset: harw_protocol::uia::AssistantMemoryPreset,
    pub(crate) automatic_recall: bool,
    pub(crate) write: Option<String>,
    /// Each with whether it is online.
    pub(crate) read: Vec<(String, bool)>,
}

/// The caller holds the sender gate. None covers every failure.
pub(crate) fn setup_memory(
    location: (&Path, &RecallDirectory),
    catalog: &PersonalUiaRecord,
    admission: &AssistantAdmission,
    processor: &str,
) -> Option<SetupMemory> {
    let (_, context, _) = admitted(location, catalog, admission, processor).ok()?;
    let namespace = Namespace::new(catalog, admission.member(), Mode::Hosted).ok()?;
    let mut store = store::Store::open(context.instance, &namespace, false).ok()?;
    let state = store.read().ok()?;
    let profile = state
        .effective(&context, profile::Conversation::Canonical)
        .ok()?;
    let automatic_recall =
        profile.automatic_recall && may_remember(context.instance, &catalog.canonical_session);
    let read = profile
        .read
        .into_iter()
        .map(|name| {
            let online = state.online(&name).is_ok();
            (name, online)
        })
        .collect();
    store.current().ok()?;
    location.1.require_current().ok()?;
    Some(SetupMemory {
        preset: profile.preset,
        automatic_recall,
        write: profile.write,
        read,
    })
}

impl SpaceSelection {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        RecordSelector::selection(text).map(|records| Self {
            records,
            automatic: None,
        })
    }

    /// Whether the search behind an automatic selection missed something.
    pub(crate) fn partial(&self) -> bool {
        self.automatic.as_ref().is_some_and(|chosen| chosen.partial)
    }

    /// Records that match this message, if its conversation recalls without
    /// being asked. The caller holds the sender gate. None also covers every
    /// failure, because nobody asked for these records. `project` is the
    /// project with its own memory that asks, and the most records it may take.
    pub(crate) fn automatic(
        location: (&Path, &RecallDirectory),
        catalog: &PersonalUiaRecord,
        admission: &AssistantAdmission,
        processor: &str,
        message: &str,
        max_bytes: usize,
        project: Option<(&Arc<ResolvedHomeContext>, usize)>,
    ) -> Option<Self> {
        let filter = project.map(|(project, hits)| OriginFilter {
            project: Arc::clone(project),
            hits,
        });
        // Without anything to read not even the store is opened.
        if filter
            .as_ref()
            .is_some_and(|filter| filter.hits == 0 || !filter.open())
        {
            return None;
        }
        let (_, context, destination) = admitted(location, catalog, admission, processor).ok()?;
        let namespace = Namespace::new(catalog, admission.member(), Mode::Hosted).ok()?;
        let mut store = store::Store::open(context.instance, &namespace, false).ok()?;
        let state = store.read().ok()?;
        let selected = state
            .automatic(&context, &destination, message, max_bytes, filter)
            .ok()??;
        store.current().ok()?;
        location.1.require_current().ok()?;
        Some(selected)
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
        let (remote, context, destination) = admitted(location, catalog, admission, processor)?;
        let (directory, member) = (location.1, admission.member());
        let filter = self
            .automatic
            .as_ref()
            .and_then(|chosen| chosen.filter.as_ref());
        if filter.is_some_and(|filter| !filter.open()) {
            return Err(unavailable());
        }
        let namespace = Namespace::new(catalog, member, Mode::Hosted)?;
        let mut store = store::Store::open(context.instance, &namespace, false)?;
        let state = store.read()?;
        let (own, others) = state.split_own(&self.records);
        // An own space that is gone must not become a shared one of the same
        // name, and a changed pin ends the choice made under it.
        if let Some(chosen) = &self.automatic
            && (!others.is_empty() || state.recalling(&context)?.revision != chosen.pin)
        {
            return Err(unavailable());
        }
        let root = (!others.is_empty())
            .then(|| shared::root(&remote))
            .transpose()?;
        let shared_namespace = Namespace::shared(catalog, member)?;
        let shared = match &root {
            Some(root) if self.records.len() <= federation::MAX_SELECTION => {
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
            None => state.authorize_all(&context, &destination, &self.records)?,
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
                    &self.records,
                ))?;
                (
                    proof,
                    own.map_or(*deadline, |(_, until)| until.min(*deadline)),
                )
            }
        };
        let proof = match &self.automatic {
            Some(chosen) => digest(&("uia-space-release-automatic/v1", proof, chosen.pin))?,
            None => proof,
        };
        if expected.is_some_and(|p| p != proof) {
            return Err(unavailable());
        }
        if let Some(filter) = filter
            && !self
                .records
                .iter()
                .all(|selector| filter.admits(&state, &context, selector))
        {
            return Err(unavailable());
        }
        let mount = PersonalFactNamespace::from_instance(&catalog.instance);
        let mut hits = Vec::with_capacity(self.records.len());
        for selector in &self.records {
            let (state, context, scope) = match &shared {
                Some((context, _, shared, _)) if !state.spaces.contains_key(&selector.space) => {
                    (shared, context, MemoryStorageScope::Shared)
                }
                _ => (&state, &context, state.kind(&selector.space)?),
            };
            hits.push(state.evidence(context, &mount.space, scope, selector)?);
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

    /// Where a record that was not derived was learned. Whatever cannot be
    /// proved is unknown and never general.
    fn knowledge_origin(&self, context: &Context<'_>, selector: &RecordSelector) -> Origin {
        let (Ok(space), Ok((_, value))) =
            (self.online(&selector.space), self.live_record(selector))
        else {
            return Origin::Unknown;
        };
        match &space.external {
            // A copy keeps the kind of place it came from, but not its label.
            None => match &value.transferred {
                None => Origin::General,
                Some(from) if from.residence == model::Residence::Project => Origin::Project(None),
                Some(_) => Origin::Unknown,
            },
            // Only a verified ordinary project can be mounted.
            Some(root) if root.scope() == FactScope::Project => Origin::Project(None),
            Some(_) => self
                .profile_label(context, selector)
                .unwrap_or(Origin::Unknown),
        }
    }

    /// The label of a mounted profile fact. The approved version covers digest,
    /// inode and change time of the file. It holds before and after the label
    /// is read, so the label belongs to exactly this text.
    fn profile_label(&self, context: &Context<'_>, selector: &RecordSelector) -> Option<Origin> {
        let (_, value) = self.live_record(selector).ok()?;
        self.open_body(context, selector).ok()?;
        let profile = harw_home::active_profile_name(context.home);
        let memories = harw_home::profile_dir(context.home, &profile)
            .ok()?
            .join("memories");
        let store = FactStore::open_existing(memories, FactScope::Global).ok()?;
        let fact = store.read(&selector.fact).ok()??;
        let origin = store.origin_of(&fact, |_| false);
        let body = Zeroizing::new(fact.body);
        if ContentDigest::of(body.as_bytes()) != value.digest {
            return None;
        }
        self.open_body(context, selector).ok()?;
        Some(origin)
    }

    /// The caller has authorized the record for its destination.
    fn evidence(
        &self,
        context: &Context<'_>,
        namespace: &str,
        scope: MemoryStorageScope,
        selector: &RecordSelector,
    ) -> Result<AuthorizedEvidence, HostError> {
        let (record, value) = self.live_record(selector)?;
        let body = self.open_body(context, selector)?;
        Ok(AuthorizedEvidence {
            scope,
            namespace: namespace.to_owned(),
            storage_node: context.storage_node().to_owned(),
            selector: selector.clone(),
            revision: record.revision,
            updated: record.updated,
            digest: value.digest,
            body: body.to_string(),
        })
    }

    /// The profile of the canonical conversation, if it recalls without being
    /// asked. An excluded conversation or an unreadable choice never does.
    fn recalling(&self, context: &Context<'_>) -> Result<profile::EffectiveProfile, HostError> {
        let context = &context.installed()?;
        let profile = self.effective(context, profile::Conversation::Canonical)?;
        if !profile.pinned
            || !profile.automatic_recall
            || !may_remember(context.instance, &context.catalog.canonical_session)
        {
            return Err(unavailable());
        }
        Ok(profile)
    }

    /// Best matches for one message within `max_bytes` of the marked
    /// projection. None without a hit, also if something was not searched. A
    /// record that `filter` leaves out has no trace in the result.
    fn automatic(
        &self,
        context: &Context<'_>,
        destination: &Destination<'_>,
        message: &str,
        max_bytes: usize,
        filter: Option<OriginFilter>,
    ) -> Result<Option<SpaceSelection>, HostError> {
        let context = &context.installed()?;
        let profile = self.recalling(context)?;
        let terms = terms(message);
        if terms.is_empty() {
            return Ok(None);
        }
        let (hits, mut partial) = self.scan(
            context,
            &profile.read,
            Some(Instant::now() + SEARCH_TIME),
            // Everything that a named recall of this one record needs.
            |selector| {
                // What the owner marked as sensitive needs a named recall.
                if !self.automatic_allowed(selector) {
                    return None;
                }
                let (_, until) = self
                    .authorize_all(context, destination, std::slice::from_ref(selector))
                    .ok()?;
                filter
                    .as_ref()
                    .is_none_or(|filter| filter.admits(self, context, selector))
                    .then_some(until)
            },
            |selector, body| matching(&terms, selector, body),
        );
        let mount = PersonalFactNamespace::from_instance(&context.catalog.instance);
        let node = context.catalog.coordinator_node.as_str();
        let limit = filter.as_ref().map_or(federation::MAX_SELECTION, |filter| {
            filter.hits.min(federation::MAX_SELECTION)
        });
        let mut chosen = Vec::new();
        for hit in hits {
            if chosen.len() >= limit {
                partial = true;
                break;
            }
            let found = self
                .kind(&hit.selector.space)
                .and_then(|scope| self.evidence(context, &mount.space, scope, &hit.selector));
            let Ok(found) = found else {
                partial = true;
                continue;
            };
            chosen.push(found);
            // A later and smaller match can still fit.
            if federation::hosted_projection(&mount.space, node, &chosen, max_bytes, true).is_none()
            {
                chosen.pop();
                partial = true;
            }
        }
        if chosen.is_empty() {
            return Ok(None);
        }
        Ok(Some(SpaceSelection {
            records: chosen.into_iter().map(|hit| hit.selector).collect(),
            automatic: Some(Automatic {
                pin: profile.revision,
                partial,
                filter,
            }),
        }))
    }

    fn destination_right(
        &self,
        context: &Context<'_>,
        destination: &Destination<'_>,
        selector: &RecordSelector,
    ) -> Result<Admission, HostError> {
        let context = &context.installed()?;
        if !matches!(destination.right, Right::Inference | Right::Outreach)
            || !context.catalog.is_active()
        {
            return Err(unavailable());
        }
        let (record, value, read, deadline) = self.read_right(context, selector)?;
        // A pin of the canonical conversation counts at every release.
        let profile = self.effective(context, profile::Conversation::Canonical)?;
        if !profile.covers(self, selector)? {
            return Err(unavailable());
        }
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
        let context = &context.installed()?;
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

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|letter: char| !letter.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

/// The words of a message that can name something remembered.
fn terms(message: &str) -> BTreeSet<String> {
    words(message)
        .map(str::to_lowercase)
        .filter(|word| word.chars().count() >= MIN_TERM_CHARS && !is_stop(word))
        .collect()
}

/// How many of the terms occur in the names or in the text of a record.
fn matching(terms: &BTreeSet<String>, selector: &RecordSelector, body: &str) -> usize {
    let folded = Zeroizing::new(body.to_lowercase());
    let present: BTreeSet<&str> = [&selector.space, &selector.fact, &*folded]
        .into_iter()
        .flat_map(|text| words(text))
        .collect();
    terms
        .iter()
        .filter(|term| present.iter().any(|word| same_word(term, word)))
        .count()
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
            owner: MemoryOwner::Installed { catalog, member },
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
        if !value.origins.is_empty() || !state.automatic_allowed(&selector) {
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
        owner: MemoryOwner::Installed { catalog, member },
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
        || !state.automatic_allowed(&selector)
        || approval.record_revision.get() != fact.revision
        || approval.digest != fact.digest
        || approval.disclosure_revision != fact.grant_revision
        || Timestamp::now() >= deadline
    {
        return Err(unavailable());
    }
    Ok(deadline)
}

#[cfg(test)]
mod tests {
    use std::{error::Error, fs, os::unix::fs::PermissionsExt as _};

    use clap::Parser as _;
    use harw_home::{
        UiaPrincipal,
        project_registry::{PolicyChange, update_policy},
    };
    use harw_memory::{Fact, FactType, OriginLabel};

    use super::{
        super::tests::{Fixture, write},
        *,
    };
    use crate::{
        cli::{Cli, Command, UiaAction},
        personal_uia_memory::MemoryAction,
        runtime_entry::{memory_fixture::World, profile_memory_context},
    };

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;

    const ROUTE: &str = "fixture-route";
    const ROOM: usize = 3000;
    const QUESTION: &str = "How often do the tomatoes get water?";

    /// Own spaces with one readable record each. Only those marked true are
    /// approved for the model. The last one is the latest.
    fn seeded(rows: &[(&str, &str, bool)]) -> TestResult<Fixture> {
        let f = Fixture::new(Mode::Hosted)?;
        let names: Vec<&str> = rows.iter().map(|(name, ..)| *name).collect();
        for name in &names {
            f.create(name)?;
        }
        for (revision, (space, body, approved)) in (0_u64..).zip(rows) {
            f.select(&names, space, revision)?;
            f.allow(&format!("write-{space}"), Right::Write, space)?;
            f.change(&format!("seed-{space}"), write(space, 0, None), Some(*body))?;
            f.allow(&format!("read-{space}"), Right::Read, space)?;
            if *approved {
                f.allow(&format!("model-{space}"), Right::Inference, space)?;
            }
        }
        Ok(f)
    }

    fn pin(f: &Fixture, revision: u64, read: &[&str], automatic_recall: bool) -> TestResult {
        f.change(
            &format!("pin-{revision}"),
            Action::Profile(profile::Command::Pin {
                preset: profile::Preset::CloudPersonal,
                expected_revision: revision,
                thread: None,
                read: read.iter().map(|name| (*name).to_owned()).collect(),
                write: None,
                no_memory: false,
                automatic_recall,
            }),
            None,
        )?;
        Ok(())
    }

    /// The chosen spaces and whether something is missing.
    type Found = Option<(Vec<String>, bool)>;

    fn find(f: &Fixture, message: &str, processor: &str, max_bytes: usize) -> TestResult<Found> {
        find_with(f, message, processor, max_bytes, None)
    }

    /// The same search for the conversation of a project with its own memory.
    fn find_within(
        f: &Fixture,
        message: &str,
        project: &Arc<ResolvedHomeContext>,
        hits: usize,
    ) -> TestResult<Found> {
        let filter = OriginFilter {
            project: Arc::clone(project),
            hits,
        };
        find_with(f, message, ROUTE, ROOM, Some(filter))
    }

    fn find_with(
        f: &Fixture,
        message: &str,
        processor: &str,
        max_bytes: usize,
        filter: Option<OriginFilter>,
    ) -> TestResult<Found> {
        let context = f.context(true);
        let send = context.send.ok_or("no send grant")?;
        let destination = Destination {
            right: Right::Inference,
            send_revision: send.revision,
            send_expiry: send.expires_at,
            processor,
        };
        let found = f
            .state()?
            .automatic(&context, &destination, message, max_bytes, filter)?;
        Ok(found.map(|selection| {
            let partial = selection.partial();
            let spaces = selection.records.into_iter().map(|row| row.space);
            (spaces.collect(), partial)
        }))
    }

    fn only(space: &str, partial: bool) -> Found {
        Some((vec![space.to_owned()], partial))
    }

    #[test]
    fn only_a_pin_with_the_switch_recalls_without_being_asked() -> TestResult {
        let f = seeded(&[("garden", "Tomatoes want water twice a week.\n", true)])?;
        assert!(find(&f, QUESTION, ROUTE, ROOM).is_err());
        pin(&f, 0, &[], false)?;
        assert!(find(&f, QUESTION, ROUTE, ROOM).is_err());
        pin(&f, 1, &[], true)?;
        assert_eq!(find(&f, QUESTION, ROUTE, ROOM)?, only("garden", false));
        // The name of a space or fact also matches.
        assert_eq!(
            find(&f, "Und im Garden?", ROUTE, ROOM)?,
            only("garden", false)
        );
        for silent in ["", "What about that?", "Zeppelin!"] {
            assert_eq!(find(&f, silent, ROUTE, ROOM)?, None);
        }

        // Every change of the pin ends a choice made under the earlier one.
        let context = f.context(false);
        assert_eq!(f.state()?.recalling(&context)?.revision, 2);
        pin(&f, 2, &["garden"], true)?;
        assert_eq!(f.state()?.recalling(&context)?.revision, 3);
        pin(&f, 3, &["garden"], false)?;
        assert!(f.state()?.recalling(&context).is_err());
        Ok(())
    }

    #[test]
    fn a_record_without_every_right_leaves_no_trace() -> TestResult {
        let f = seeded(&[
            ("garden", "Tomatoes want water twice a week.\n", true),
            ("kitchen", "Tomatoes are in the lower drawer.\n", false),
        ])?;
        pin(&f, 0, &[], true)?;
        assert_eq!(find(&f, QUESTION, ROUTE, ROOM)?, only("garden", false));
        assert_eq!(find(&f, QUESTION, "other-route", ROOM)?, None);
        assert_eq!(find(&f, "Which drawer?", ROUTE, ROOM)?, None);
        // A narrower pin hides the approved space too.
        pin(&f, 1, &["kitchen"], true)?;
        assert_eq!(find(&f, QUESTION, ROUTE, ROOM)?, None);
        Ok(())
    }

    #[test]
    fn a_source_that_is_offline_is_admitted_only_beside_a_match() -> TestResult {
        let f = seeded(&[
            ("garden", "Tomatoes want water twice a week.\n", true),
            ("travel", "The train to Berlin leaves early.\n", true),
        ])?;
        pin(&f, 0, &[], true)?;
        let train = "When is my train to Berlin?";
        assert_eq!(find(&f, train, ROUTE, ROOM)?, only("travel", false));
        f.change(
            "suspend",
            Action::Availability {
                space: "travel".into(),
                online: false,
            },
            None,
        )?;
        assert_eq!(find(&f, QUESTION, ROUTE, ROOM)?, only("garden", true));
        assert_eq!(find(&f, train, ROUTE, ROOM)?, None);
        Ok(())
    }

    #[test]
    fn a_match_without_room_is_left_out_and_reported() -> TestResult {
        let long = format!("Tomatoes {}\n", "and basil ".repeat(60));
        let f = seeded(&[
            ("garden", "Tomatoes want water twice a week.\n", true),
            ("recipes", long.as_str(), true),
        ])?;
        pin(&f, 0, &[], true)?;
        // The latest record comes first if both match equally.
        let question = "Any news about tomatoes?";
        let both = Some((vec!["recipes".to_owned(), "garden".to_owned()], false));
        assert_eq!(find(&f, question, ROUTE, ROOM)?, both);
        assert_eq!(find(&f, question, ROUTE, 400)?, only("garden", true));
        assert_eq!(find(&f, question, ROUTE, 20)?, None);
        Ok(())
    }

    #[test]
    fn an_excluded_conversation_or_an_unreadable_choice_recalls_nothing() -> TestResult {
        let f = seeded(&[("garden", "Tomatoes want water twice a week.\n", true)])?;
        pin(&f, 0, &[], true)?;
        let context = f.context(false);
        let choice = context.home.join(".personal-conversation-memory.json");
        let excluded = |session: &str| json!({"version": 1, "excluded": [session]}).to_string();
        for (bytes, allowed) in [
            (excluded("another-session"), true),
            (excluded(context.record().canonical_session.as_str()), false),
            ("{".to_owned(), false),
        ] {
            fs::write(&choice, bytes)?;
            fs::set_permissions(&choice, fs::Permissions::from_mode(0o600))?;
            assert_eq!(find(&f, QUESTION, ROUTE, ROOM).is_ok(), allowed);
        }
        Ok(())
    }

    /// A project with its own memory, with all switches off at first.
    struct Garden {
        world: World,
        folder: PathBuf,
    }

    impl Garden {
        fn new() -> TestResult<Self> {
            let world = World::new()?;
            let folder = world.isolated("garden")?;
            Ok(Self { world, folder })
        }

        fn resolve(&self) -> TestResult<Arc<ResolvedHomeContext>> {
            let context = profile_memory_context(&self.world.home, &self.folder)?;
            Ok(Arc::new(context))
        }

        fn switched(
            &self,
            general: bool,
            unknown: bool,
            projects: bool,
        ) -> TestResult<Arc<ResolvedHomeContext>> {
            let now = self.resolve()?;
            update_policy(
                &self.world.home,
                now.memory.project().ok_or("no project")?,
                &UiaPrincipal::profile_root("default")?,
                now.memory.policy_revision().ok_or("no revision")?,
                PolicyChange {
                    read_general: Some(general),
                    include_unknown_origin: Some(unknown),
                    read_projects: Some(projects),
                    released: None,
                },
            )?;
            self.resolve()
        }
    }

    fn fact(scope: FactScope, body: &str) -> Fact {
        let now = time::OffsetDateTime::now_utc();
        Fact {
            name: "label".into(),
            description: "garden fixture".into(),
            fact_type: FactType::Fact,
            scope,
            created: now,
            updated: now,
            confidence: 1.0,
            sources: Vec::new(),
            tags: Vec::new(),
            body: body.into(),
        }
    }

    fn mount(f: &Fixture, space: &str, source: &[&str]) -> TestResult {
        let base = ["harw", "uia", "memory", "--device", "device-a", "spaces"];
        let record = ["--space", space, "--fact", "label"];
        let cli = Cli::try_parse_from(
            [
                base.as_slice(),
                &["mount", "--expected-revision", "0"],
                &record,
                source,
            ]
            .concat(),
        )?;
        let Some(Command::Uia {
            action: UiaAction::Memory(args),
        }) = cli.command
        else {
            return Err("wrong command".into());
        };
        let MemoryAction::Spaces(spaces) = args.action else {
            return Err("wrong memory action".into());
        };
        f.change(&format!("mount-{space}"), spaces.action, None)?;
        Ok(())
    }

    /// The own space `garden`, a fact of an ordinary project as `repo` and one
    /// of the profile with this label as `profile`. All are approved, and
    /// `garden` matches the question best.
    fn mounted(label: Option<OriginLabel>) -> TestResult<Fixture> {
        let f = seeded(&[("garden", "Tomatoes want water twice a week.\n", true)])?;
        let home = f.context(false).home.to_path_buf();
        let repo = home.join("fixture-repository");
        let wall = fact(FactScope::Project, "Tomatoes grow beside the south wall.");
        FactStore::open(repo.join(".harw/memories"), FactScope::Project)?.write(&wall)?;
        harw_home::trust_project(&home, &repo)?;
        let mut store = FactStore::open(home.join("profiles/default/memories"), FactScope::Global)?;
        if let Some(label) = label {
            store = store.with_origin(label);
        }
        store.write(&fact(FactScope::Global, "Tomatoes like a sunny place."))?;

        let project = harw_home::project_key(&repo);
        mount(&f, "repo", &["--project-key", &project])?;
        mount(&f, "profile", &["--profile-source"])?;
        f.select(&["garden", "repo", "profile"], "garden", 1)?;
        for space in ["repo", "profile"] {
            f.allow(&format!("read-{space}"), Right::Read, space)?;
            f.allow(&format!("model-{space}"), Right::Inference, space)?;
        }
        pin(&f, 0, &[], true)?;
        Ok(f)
    }

    #[test]
    fn the_switches_of_a_project_select_by_origin() -> TestResult {
        const GENERAL: (bool, bool, bool) = (true, false, false);
        const UNKNOWN: (bool, bool, bool) = (true, true, false);
        const PROJECTS: (bool, bool, bool) = (false, false, true);
        const BOTH: (bool, bool, bool) = (true, false, true);
        let project = Garden::new()?;
        let known = project.resolve()?;
        let known = known.memory.project().ok_or("no project")?;
        let known = harw_memory::ProjectId::parse(known.as_str())?;
        let rows: [(_, &[(_, &[&str])]); 3] = [
            (
                Some(OriginLabel::General),
                &[
                    (GENERAL, &["garden", "profile"]),
                    (PROJECTS, &["repo"]),
                    (BOTH, &["garden", "profile", "repo"]),
                ],
            ),
            (
                Some(OriginLabel::Project(known)),
                &[
                    (GENERAL, &["garden"]),
                    (UNKNOWN, &["garden"]),
                    (PROJECTS, &["profile", "repo"]),
                    (BOTH, &["garden", "profile", "repo"]),
                ],
            ),
            (
                None,
                &[
                    (GENERAL, &["garden"]),
                    (UNKNOWN, &["garden", "profile"]),
                    (PROJECTS, &["repo"]),
                    (BOTH, &["garden", "repo"]),
                ],
            ),
        ];
        for (label, cases) in rows {
            let f = mounted(label.clone())?;
            for (switches, expected) in cases {
                let (general, unknown, projects) = *switches;
                let context = project.switched(general, unknown, projects)?;
                let (mut spaces, partial) =
                    find_within(&f, QUESTION, &context, 8)?.ok_or("nothing found")?;
                spaces.sort();
                assert_eq!(spaces, *expected, "{label:?} {switches:?}");
                assert!(!partial, "{label:?} {switches:?}");
            }
            let closed = project.switched(false, false, false)?;
            assert_eq!(find_within(&f, QUESTION, &closed, 8)?, None);
        }
        Ok(())
    }

    #[test]
    fn a_hidden_record_takes_no_place_and_a_reached_limit_is_reported() -> TestResult {
        let project = Garden::new()?;
        let f = mounted(None)?;
        // The better match of the own space is hidden here.
        let projects = project.switched(false, false, true)?;
        assert_eq!(
            find_within(&f, QUESTION, &projects, 1)?,
            only("repo", false)
        );
        let general = project.switched(true, false, false)?;
        assert_eq!(
            find_within(&f, QUESTION, &general, 1)?,
            only("garden", false)
        );
        let both = project.switched(true, false, true)?;
        assert_eq!(find_within(&f, QUESTION, &both, 1)?, only("garden", true));
        Ok(())
    }

    #[test]
    fn a_derived_record_has_the_origins_of_its_sources() -> TestResult {
        let f = Fixture::new(Mode::Hosted)?;
        for space in ["a", "shared", "c"] {
            f.create(space)?;
            f.allow(&format!("write-{space}"), Right::Write, space)?;
        }
        for (revision, space) in (0_u64..).zip(["a", "shared"]) {
            f.select(&["a", "shared"], space, revision)?;
            let body = Some("Tomatoes want water.\n");
            f.change(&format!("seed-{space}"), write(space, 0, None), body)?;
            f.allow(&format!("read-{space}"), Right::Read, space)?;
            f.allow(&format!("model-{space}"), Right::Inference, space)?;
            f.allow(&format!("move-{space}"), Right::Derive, space)?;
        }
        f.select(&["a", "shared"], "c", 2)?;
        f.change(
            "derive-c",
            write("c", 0, Some("a:label,shared:label")),
            Some("Basil likes warm soil.\n"),
        )?;
        f.allow("read-c", Right::Read, "c")?;
        f.select(&["a", "shared", "c"], "c", 3)?;
        f.allow("model-c", Right::Inference, "c")?;
        pin(&f, 0, &[], true)?;

        let project = Garden::new()?;
        let question = "Which soil does basil like?";
        let general = project.switched(true, false, false)?;
        assert_eq!(find_within(&f, question, &general, 8)?, only("c", false));
        let projects = project.switched(false, false, true)?;
        assert_eq!(find_within(&f, question, &projects, 8)?, None);
        Ok(())
    }

    #[test]
    fn a_copy_from_another_place_is_not_general() -> TestResult {
        use model::{Residence, TransferOrigin};
        let f = seeded(&[("garden", "Tomatoes want water twice a week.\n", true)])?;
        let selector = RecordSelector {
            space: "garden".to_owned(),
            fact: "label".to_owned(),
        };
        let context = f.context(false);
        let mut state = f.state()?;
        assert_eq!(state.knowledge_origin(&context, &selector), Origin::General);
        for (residence, expected) in [
            (Residence::Project, Origin::Project(None)),
            (Residence::Profile, Origin::Unknown),
            (Residence::Local, Origin::Unknown),
            (Residence::Hosted, Origin::Unknown),
        ] {
            let value = state
                .spaces
                .get_mut("garden")
                .and_then(|space| space.records.get_mut("label"))
                .and_then(|record| record.value.as_mut())
                .ok_or("no record")?;
            value.transferred = Some(TransferOrigin {
                residence,
                revision: NonZeroU64::MIN,
                digest: value.digest,
                at: Timestamp::now(),
                sensitive: false,
            });
            assert_eq!(state.knowledge_origin(&context, &selector), expected);
        }
        Ok(())
    }

    #[test]
    fn the_switches_of_a_project_add_no_right() -> TestResult {
        let f = seeded(&[
            ("garden", "Tomatoes want water twice a week.\n", true),
            ("kitchen", "Tomatoes are in the lower drawer.\n", false),
        ])?;
        let project = Garden::new()?.switched(true, true, true)?;
        assert!(find_within(&f, QUESTION, &project, 8).is_err());
        pin(&f, 0, &[], false)?;
        assert!(find_within(&f, QUESTION, &project, 8).is_err());
        pin(&f, 1, &[], true)?;
        let found = find_within(&f, QUESTION, &project, 8)?;
        assert_eq!(found, only("garden", false));
        assert_eq!(find_within(&f, "Which drawer?", &project, 8)?, None);
        Ok(())
    }

    #[test]
    fn only_a_current_switch_of_an_isolated_project_opens_the_store() -> TestResult {
        let project = Garden::new()?;
        let filter = |project: &Arc<ResolvedHomeContext>| OriginFilter {
            project: Arc::clone(project),
            hits: 8,
        };
        assert!(!filter(&project.resolve()?).open());
        let general = filter(&project.switched(true, false, false)?);
        assert!(general.open());
        let projects = filter(&project.switched(false, false, true)?);
        assert!(projects.open());
        // The switch of the older context is off now.
        assert!(!general.open());
        project.switched(false, false, false)?;
        assert!(!projects.open());

        let folder = project.world.folder("open")?;
        let ordinary = Arc::new(profile_memory_context(&project.world.home, &folder)?);
        assert_eq!(ordinary.memory.state(), ProjectMemoryState::Ordinary);
        assert!(!filter(&ordinary).open());
        Ok(())
    }
}
