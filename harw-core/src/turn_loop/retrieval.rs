//! Projection and reuse of pure context reads before ordinary admission.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use harw_agent_dsl::executable::{ContextProgram, SnapshotId};
use harw_agent_dsl::roles::AgentRoleId;
use harw_context::{ContextCeiling, Fragment};
use harw_extension_api::TurnInputContext;
use harw_extension_api::contributors::{
    ContextOutput, ContextProvider, ContextRead, ContextReadRequest, ContextSourceRevision,
};
use harw_types::{ApprovalActor, ContentDigest, ItemId, ModelId, ProviderId, SessionId, TurnId};

use crate::activation::SessionActivation;
use crate::cancel::CancelToken;
use crate::context_budget::{ContextBudget, parsed_selectors};
use crate::mode::InteractionMode;
use crate::session::AgentSession;

const MAX_CACHE_BYTES: usize = 256 * 1024;
const MAX_CACHE_SOURCES: usize = 16;

pub(crate) struct CacheProvenance {
    pub profile: PathBuf,
    pub provider: Option<ProviderId>,
    pub model: Option<ModelId>,
}

#[derive(Clone, PartialEq)]
struct CacheScope {
    session: SessionId,
    profile: PathBuf,
    actor: ApprovalActor,
    authority: ContentDigest,
    mode: InteractionMode,
    role: AgentRoleId,
    provider: ProviderId,
    model: ModelId,
    executable: Option<SnapshotId>,
    activation: SessionActivation,
    ceiling: ContextCeiling,
    program: Option<ContextProgram>,
    budget: ContextBudget,
}

impl CacheScope {
    fn for_request(session: &AgentSession, input: &TurnInputContext) -> Option<Self> {
        if session.id() != &input.session_id {
            return None;
        }
        let provenance = session.context_cache_provenance.as_ref()?;
        let (provider, model) = match (session.active_provider(), session.active_model()) {
            (None, None) => (provenance.provider.as_ref()?, provenance.model.as_ref()?),
            (Some(provider), Some(model)) => (provider, model),
            _ => return None,
        };
        let spawn = session.spawn_context()?;
        let authority = spawn.sandbox.authority();
        // Runtime grants have their own trusted origin. A policy-backed
        // grant includes its policy digest. Never reuse an inferred grant.
        match authority.origin() {
            harw_authority::AuthorityOrigin::Runtime => {}
            harw_authority::AuthorityOrigin::Policy { policy_digest, .. }
                if !policy_digest.is_empty() => {}
            _ => return None,
        }
        let authority = serde_json::to_vec(&(authority.workspace(), authority.snapshot())).ok()?;
        Some(Self {
            session: session.id().clone(),
            profile: provenance.profile.clone(),
            actor: spawn.approval_actor.clone()?,
            authority: ContentDigest::of(&authority),
            mode: session.mode(),
            role: spawn.organizational_role,
            provider: provider.clone(),
            model: model.clone(),
            executable: session.executable_snapshot_id().cloned(),
            activation: session.activation().clone(),
            ceiling: spawn.ceiling.clone()?,
            program: session.context_program().cloned(),
            budget: session.context_budget(),
        })
    }
}

struct ReadKey {
    source: Weak<dyn ContextProvider>,
    revision: ContentDigest,
    turn: Option<(TurnId, ContentDigest)>,
    outputs: Vec<ContextOutput>,
}

struct CachedRead {
    key: ReadKey,
    fragments: Vec<Fragment>,
    bytes: usize,
}

#[derive(Default)]
struct CacheState {
    scope: Option<CacheScope>,
    entries: Vec<CachedRead>,
}

#[derive(Default)]
pub(crate) struct ContextCache(Mutex<CacheState>);

impl ContextCache {
    fn set_scope(&self, scope: Option<CacheScope>) {
        if let Ok(mut state) = self.0.lock()
            && state.scope != scope
        {
            state.entries.clear();
            state.scope = scope;
        }
    }

    fn lookup(&self, key: &ReadKey) -> Option<Vec<Fragment>> {
        let mut state = self.0.lock().ok()?;
        state.scope.as_ref()?;
        let index = state
            .entries
            .iter()
            .position(|entry| Weak::ptr_eq(&entry.key.source, &key.source))?;
        let entry = state.entries.remove(index);
        if entry.key.revision != key.revision
            || entry.key.turn != key.turn
            || entry.key.outputs != key.outputs
        {
            return None;
        }
        let fragments = entry.fragments.clone();
        state.entries.push(entry);
        Some(fragments)
    }

    fn invalidate(&self, source: &Weak<dyn ContextProvider>) {
        if let Ok(mut state) = self.0.lock() {
            state
                .entries
                .retain(|entry| !Weak::ptr_eq(&entry.key.source, source));
        }
    }

    fn insert(&self, key: ReadKey, fragments: &[Fragment]) {
        // Count complete stored fragments, including provenance and labels.
        // Over-sized values proceed through normal admission without reuse.
        let Some(bytes) = fragments.iter().try_fold(0usize, |total, fragment| {
            let serialized = serde_json::to_vec(fragment).ok()?;
            total.checked_add(serialized.len())
        }) else {
            return;
        };
        if bytes > MAX_CACHE_BYTES {
            return;
        }
        if let Ok(mut state) = self.0.lock() {
            if state.scope.is_none() {
                return;
            }
            state
                .entries
                .retain(|entry| !Weak::ptr_eq(&entry.key.source, &key.source));
            let mut used: usize = state.entries.iter().map(|entry| entry.bytes).sum();
            while state.entries.len() >= MAX_CACHE_SOURCES || used + bytes > MAX_CACHE_BYTES {
                used -= state.entries.remove(0).bytes;
            }
            state.entries.push(CachedRead {
                key,
                fragments: fragments.to_vec(),
                bytes,
            });
        }
    }
}

#[derive(Clone)]
struct RevisionWitness {
    source: Weak<dyn ContextProvider>,
    revision: ContentDigest,
    outputs: Vec<ContextOutput>,
    observed: Option<Vec<(ContextOutput, crate::context_ledger_hook::FragmentFacts)>>,
    admitted: Option<Vec<ContextOutput>>,
}

#[derive(Clone, Default)]
pub(super) struct ContextRevisions(Vec<RevisionWitness>);

impl ContextRevisions {
    /// Ordered, fixed-size revision witnesses. No provider labels, fragment
    /// content, user query or history text participate in diagnostics.
    pub(super) fn inspector_revision(&self) -> Option<ContentDigest> {
        if self.0.is_empty() {
            return None;
        }
        let mut revisions = Vec::with_capacity(self.0.len().saturating_mul(32));
        for witness in &self.0 {
            revisions.extend_from_slice(witness.revision.as_bytes());
        }
        Some(ContentDigest::of(&revisions))
    }

    pub(super) fn has_response_observers(&self) -> bool {
        self.0.iter().any(|witness| witness.observed.is_some())
    }

    pub(super) fn into_attempt(
        mut self,
        session: &AgentSession,
        input: &TurnInputContext,
        gathered: Option<&[crate::context_ledger_hook::FragmentFacts]>,
        selected: Option<&[crate::context_ledger_hook::FragmentFacts]>,
    ) -> Option<ContextAttempt> {
        if self.0.is_empty() {
            return None;
        }
        // Only a unique originating fragment with an exact selected identity
        // is attributable. No label-only fallback for legacy assembly.
        if let (Some(gathered), Some(selected)) = (gathered, selected) {
            for witness in &mut self.0 {
                if let Some(observed) = &witness.observed {
                    witness.admitted = Some(observed.iter().filter_map(|(output, fact)| {
                        let unique = |facts: &[crate::context_ledger_hook::FragmentFacts]| {
                            facts.iter().filter(|other| fact.same_identity(other)).count() == 1
                        };
                        (unique(gathered) && unique(selected)
                            && observed.iter().filter(|(other, _)| other == output).count() == 1)
                            .then_some(*output)
                    }).collect());
                }
            }
        }
        Some(ContextAttempt {
            revisions: self,
            input: input.clone(),
            user_query: session.history().last_user_text().map(str::to_owned),
            cache: Arc::downgrade(&session.context_cache),
            stale: Arc::new(AtomicBool::new(false)),
        })
    }
}

/// A request-scoped live read fence. It owns neither a source nor its cache.
// A tool proposal retains the revision witnesses across approval, but
// never a strong reference to the model transport's dispatch capability.
#[derive(Clone)]
pub(crate) struct ContextAttempt {
    revisions: ContextRevisions,
    input: TurnInputContext,
    user_query: Option<String>,
    cache: Weak<ContextCache>,
    stale: Arc<AtomicBool>,
}

pub(crate) const STALE_CONTEXT: &str =
    "Context source changed before model dispatch. Submit a new turn to read it again.";

/// Begin at the actual model dispatch, not at gather time. Disabled,
/// unavailable and omitted providers must clear the prior round as well.
pub(super) fn begin_response(session: &AgentSession, turn: &TurnId) -> Option<ItemId> {
    let mut round = None;
    for source in session.registry().context_providers() {
        if source.observes_context_response() {
            let id = round.get_or_insert_with(ItemId::new);
            source.begin_context_response(session.id(), turn, id);
        }
    }
    round
}

impl ContextAttempt {
    // Called exactly once by the original responding turn, never by a
    // retained tool proposal or a context-cache hit on its own.
    pub(super) fn has_response_observations(&self) -> bool {
        self.revisions.0.iter().any(|witness| witness.admitted.is_some())
    }

    pub(super) fn observe_response(&self, round: &ItemId, cancel: &CancelToken) -> bool {
        let mut observed=false;
        for witness in &self.revisions.0 {
            let Some(admitted) = &witness.admitted else { continue };
            if cancel.is_cancelled() { return false; }
            let Some(source) = witness.source.upgrade() else { continue };
            let request = ContextReadRequest {
                input: &self.input,
                outputs: Some(&witness.outputs),
                user_query: self.user_query.as_deref(),
            };
            if !self.stale.load(Ordering::Acquire)
                && source.context_revision(&request) == ContextSourceRevision::Current(witness.revision)
                && !cancel.is_cancelled()
            {
                source.observe_context_response(&request, round, witness.revision, admitted);
                observed=true;
            }
        }
        observed && !cancel.is_cancelled()
    }

    pub(crate) fn is_current(&self) -> bool {
        if self.stale.load(Ordering::Acquire) {
            return false;
        }
        let Some(cache) = self.cache.upgrade() else {
            return false;
        };
        for witness in &self.revisions.0 {
            let expected = ContextSourceRevision::Current(witness.revision);
            let request = ContextReadRequest {
                input: &self.input,
                outputs: Some(&witness.outputs),
                user_query: self.user_query.as_deref(),
            };
            if let Some(source) = witness.source.upgrade()
                && source.context_revision(&request) == expected
            {
                continue;
            }
            self.stale.store(true, Ordering::Release);
            cache.invalidate(&witness.source);
            return false;
        }
        true
    }
}

pub(super) struct Gathered {
    pub fragments: Vec<Fragment>,
    pub revisions: ContextRevisions,
}

struct Projection {
    fragments: Vec<Fragment>,
    witness: Option<RevisionWitness>,
    cache_miss: Option<ReadKey>,
}

impl Gathered {
    fn append(&mut self, session: &AgentSession, projection: Option<Projection>) {
        let Some(projection) = projection else { return };
        if let Some(key) = projection.cache_miss {
            session.context_cache.insert(key, &projection.fragments);
        }
        self.revisions.0.extend(projection.witness);
        self.fragments.extend(projection.fragments);
    }
}

pub(super) async fn gather(
    session: &AgentSession,
    input: &TurnInputContext,
    cancel: Option<&CancelToken>,
) -> Option<Gathered> {
    let stopped = || cancel.is_some_and(CancelToken::is_cancelled);
    let scope = CacheScope::for_request(session, input);
    let can_reuse = scope.is_some();
    session.context_cache.set_scope(scope);
    let mut result = Gathered {
        fragments: Vec::new(),
        revisions: ContextRevisions::default(),
    };

    if &input.session_id != session.id() {
        return Some(result);
    }

    let activation = session.activation();
    let ceiling = session
        .spawn_context()
        .and_then(|spawn| spawn.ceiling.as_ref());
    let program = session.context_program().filter(|_| ceiling.is_some());
    let exclude = program
        .map(|p| parsed_selectors(p.exclude(), "exclude"))
        .unwrap_or_default();
    let required = program
        .map(|p| parsed_selectors(p.must_include(), "must_include"))
        .unwrap_or_default();
    let user_query = session.history().last_user_text();

    let project = async |source: &Arc<dyn ContextProvider>| {
        // A ready first read can cancel the turn in the same poll in
        // which join! would otherwise start its independent neighbour.
        if stopped() {
            return None;
        }
        let outputs = source.context_outputs().map(|outputs| {
            outputs
                .iter()
                .copied()
                .filter(|output| {
                    if !activation.is_context_enabled(output.label) {
                        return false;
                    }
                    let matches = |selector: &harw_context::Selector| {
                        selector.matches(output.label) || selector.matches(output.section)
                    };
                    if exclude.iter().any(matches) {
                        return false;
                    }
                    // A mandatory rejected fragment still needs to reach admission,
                    // where the existing explicit ceiling error is produced.
                    required.iter().any(matches)
                        || ceiling.is_none_or(|ceiling| {
                            ceiling
                                .sections
                                .iter()
                                .any(|section| section.as_str() == output.section)
                                && output.trust.trust_rank() <= ceiling.max_trust.trust_rank()
                        })
                })
                .collect::<Vec<_>>()
        });
        if outputs.as_ref().is_some_and(Vec::is_empty)
            || (outputs.is_none()
                && source.declared_fragment_labels().is_some_and(|labels| {
                    labels
                        .iter()
                        .all(|label| !activation.is_context_enabled(label))
                }))
        {
            tracing::debug!(provider = source.namespace(), "context.provider_disabled");
            return None;
        }
        let request = ContextReadRequest {
            input,
            outputs: outputs.as_deref(),
            user_query,
        };
        let mut witness = None;
        let mut cache_miss = None;
        let revision = source.context_revision(&request);
        if stopped() {
            return None;
        }
        let mut fragments = match revision {
            ContextSourceRevision::Unversioned => {
                session.context_cache.invalidate(&Arc::downgrade(source));
                let read = source.read_context(&request).await;
                if read.revision == ContextSourceRevision::Unversioned
                    && outputs
                        .as_ref()
                        .is_none_or(|outputs| matches_projection(&read.fragments, outputs))
                {
                    read.fragments
                } else {
                    Vec::new()
                }
            }
            ContextSourceRevision::Unavailable => {
                session.context_cache.invalidate(&Arc::downgrade(source));
                return None;
            }
            ContextSourceRevision::Current(revision) => {
                let outputs = outputs.as_ref()?;
                let (fragments, miss) =
                    read_current(session, source, &request, revision, can_reuse).await?;
                cache_miss = miss;
                if !fragments.is_empty() {
                    let observed = source.observes_context_response().then(|| {
                        fragments.iter().filter_map(|fragment| {
                            let output = outputs.iter().find(|output|
                                output.label == fragment.label.as_str()
                                    && output.section == fragment.section.as_str()
                                    && output.trust == fragment.trust)?;
                            Some((*output, crate::context_ledger_hook::FragmentFacts::from_fragment(fragment)))
                        }).collect()
                    });
                    witness = Some(RevisionWitness {
                        source: Arc::downgrade(source),
                        revision,
                        outputs: outputs.clone(),
                        observed,
                        admitted: None,
                    });
                }
                fragments
            }
        };
        fragments.retain(|fragment| {
            let label = fragment.label.as_str();
            let label = if label.is_empty() { "unlabeled" } else { label };
            activation.is_context_enabled(label)
        });
        Some(Projection {
            fragments,
            witness,
            cache_miss,
        })
    };

    // At most two borrowed futures. Only adjacent independent sources may
    // overlap. Dropping this gather drops both reads, with no detached task
    // or partial publication from a pair. Always admit in registry order.
    let independent = |source: &Arc<dyn ContextProvider>| {
        source.independent_context_read() && source.context_outputs().is_some()
    };
    let sources = session.registry().context_providers();
    let mut index = 0;
    while let Some(left) = sources.get(index) {
        index += 1;
        let (first, second) = if independent(left)
            && let Some(right) = sources.get(index)
            && independent(right)
        {
            index += 1;
            tokio::join!(biased; project(left), project(right))
        } else {
            (project(left).await, None)
        };
        // The outer select drops pending reads. Check ready reads here,
        // before publishing either member of a pair to the cache.
        if stopped() {
            return None;
        }
        result.append(session, first);
        result.append(session, second);
    }
    (!stopped()).then_some(result)
}

fn matches_projection(fragments: &[Fragment], outputs: &[ContextOutput]) -> bool {
    fragments.iter().all(|fragment| {
        fragment.digest == ContentDigest::of(fragment.body.as_bytes())
            && outputs.iter().any(|output| {
                output.label == fragment.label.as_str()
                    && output.section == fragment.section.as_str()
                    && output.trust == fragment.trust
            })
    })
}

async fn read_current(
    session: &AgentSession,
    source: &Arc<dyn ContextProvider>,
    request: &ContextReadRequest<'_>,
    revision: ContentDigest,
    can_reuse: bool,
) -> Option<(Vec<Fragment>, Option<ReadKey>)> {
    let outputs = request.outputs?;
    let weak = Arc::downgrade(source);
    let key = if !can_reuse {
        None
    } else if source.context_reusable_across_turns() {
        Some(ReadKey {
            source: weak.clone(),
            revision,
            turn: None,
            outputs: outputs.to_vec(),
        })
    } else {
        serde_json::to_vec(&(&request.input.metadata, request.user_query))
            .ok()
            .map(|input| ReadKey {
                source: weak.clone(),
                revision,
                turn: Some((request.input.turn_id.clone(), ContentDigest::of(&input))),
                outputs: outputs.to_vec(),
            })
    };
    let expected = ContextSourceRevision::Current(revision);
    let cached = key
        .as_ref()
        .and_then(|key| session.context_cache.lookup(key));
    let hit = cached.is_some();
    let ContextRead {
        fragments,
        revision,
    } = match cached {
        Some(fragments) => ContextRead {
            fragments,
            revision: expected,
        },
        None => source.read_context(request).await,
    };
    if revision != expected
        || !matches_projection(&fragments, outputs)
        || source.context_revision(request) != expected
    {
        session.context_cache.invalidate(&weak);
        tracing::debug!(provider = source.namespace(), "context.source_changed");
        return None;
    }
    if hit {
        tracing::debug!(provider = source.namespace(), "context.source_cache_hit");
    }
    Some((fragments, key.filter(|_| !hit)))
}
