//! Explicit, bounded recall from the legacy mount or selected sealed spaces.

mod federation;
pub use federation::{PersonalRecallSelection, PersonalSpaceAuthority, PersonalSpaceDisclosure};

use std::{num::NonZeroU64, sync::Arc};

use harw_context::{Fragment, FragmentLabel, FragmentOrigin, SectionName, Stability, TrustClass};
use harw_core::{
    state_store::{StateStoreError, StateStoreResult},
    turn_loop::{PersonalTurnPurpose, TurnControl},
};
use harw_lens_types::CostEstimate;
use harw_memory::routing::MemoryProcessingMode;
pub use harw_memory::routing::mounted_facts::CurrentFactAccess;
use harw_memory::routing::mounted_facts::{FactProcessingRequest, MountedFactSource};
pub use harw_memory::routing::{
    MemorySpaceRef, MemoryStorageScope, ProcessorDestination, RemoteProcessingAuthority,
    RemoteProcessor,
};
use harw_memory::{FactScope, FactStore};
use harw_protocol::{Cursor, uia::AssistantInstanceKey};
use harw_session_store::SessionStoreError;
use harw_types::{ContentDigest, ItemId, ModelId, ProviderId};

use super::{PersonalTurnCheck, PersonalUiaBinding};
use crate::{RuntimeError, RuntimeResult};

pub const PERSONAL_RECALL_SECTION: &str = TurnControl::PERSONAL_RECALL_SECTION;
const MAX_FACT_BYTES: usize = TurnControl::MAX_PERSONAL_RECALL_BYTES;
/// Newest configuration revisions in which an earlier approval is looked up.
/// An older one needs a new review.
const MAX_ROUTE_REVISIONS: u64 = 4096;

pub type PersonalRecallSendCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// One synchronous effect under the exact independently held disclosure row.
/// The coordinator has already fenced sender authority when invoking it.
pub type PersonalRecallCommitGate =
    Arc<dyn Fn(&mut dyn FnMut() -> StateStoreResult<()>) -> StateStoreResult<()> + Send + Sync>;

pub(super) fn recall_commit_denied() -> StateStoreError {
    SessionStoreError::Io(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "personal recall reply disclosure is no longer available",
    ))
    .into()
}

/// One explicit fact selection from the coordinator's dedicated store.
/// The authority is created by the authenticated submission handler.
pub struct PersonalRecallInput {
    pub fact_name: String,
    pub store: Arc<FactStore>,
    pub authority: Arc<dyn PersonalRecallAuthority>,
}

/// Owned exact turn and configured processor binding for blocking I/O at
/// preparation and actual model dispatch.
pub(super) struct BoundPersonalRecall {
    pub binding: PersonalUiaBinding,
    pub expected_head: Cursor,
    pub message_id: ItemId,
    pub message_digest: ContentDigest,
    pub provider: ProviderId,
    pub model: ModelId,
    pub purpose: PersonalTurnPurpose,
    pub processor_route: String,
}

// A fact disclosure is specific to one foreground conversation. Other
// personal purposes have their own contracts, even on the same processor.
fn valid_recall_turn(turn: &PersonalTurnCheck<'_>, route: &str) -> bool {
    turn.purpose == PersonalTurnPurpose::Converse
        && turn.expected_head.live == 0
        && turn.binding.instance.validate().is_ok()
        && turn.binding.definition.validate().is_ok()
        && !turn.provider.as_str().trim().is_empty()
        && !turn.model.as_str().trim().is_empty()
        && !route.is_empty()
        && route.len() <= 256
        && route.trim() == route
        && !route.chars().any(char::is_control)
}

impl BoundPersonalRecall {
    pub(super) fn prepare(
        self,
        input: PersonalRecallInput,
    ) -> RuntimeResult<PreparedPersonalRecall> {
        let mut prepared = self.prepare_current(&input)?;
        let digest = prepared.fragment.digest;
        let binding = self.binding.clone();
        let recheck_input = Arc::new(input);
        let send_input = Arc::clone(&recheck_input);
        let check = Arc::clone(&prepared.provider_check);
        let original_expiry = prepared.commit_expires_at;
        prepared.provider_check = Arc::new(move || {
            // Check the original grant before touching the store. A later
            // approval of identical text cannot extend this prepared turn.
            check() && self.prepare_current(&send_input).is_ok_and(|current| {
                current.fragment.digest == digest
                    && current.commit_expires_at == original_expiry
                    && (current.provider_check)()
                    && check()
            })
        });
        let gate = Arc::clone(&prepared.commit_gate);
        prepared.commit_gate = Arc::new(move |append| {
            gate(&mut || {
                // The exact row is held here. Re-read only the selected fact
                // bytes; preparation would re-enter coordinator admission.
                let current = fact_projection_digest(
                    &binding,
                    &recheck_input.store,
                    &recheck_input.fact_name,
                )
                .map_err(|_| recall_commit_denied())?;
                if current != digest {
                    return Err(recall_commit_denied());
                }
                append()
            })
        });
        Ok(prepared)
    }

    fn prepare_current(
        &self,
        input: &PersonalRecallInput,
    ) -> RuntimeResult<PreparedPersonalRecall> {
        let namespace = PersonalFactNamespace::from_instance(&self.binding.instance.key);
        let source = namespace.memory_space(&self.binding);
        let processor = RemoteProcessor {
            route: &self.processor_route,
            provider: &self.provider,
            model: &self.model,
        };
        let route = PersonalRecallRoute {
            route: processor.route,
            provider: processor.provider,
            model: processor.model,
            destination: ProcessorDestination::RemoteInference(processor),
        };
        let turn = PersonalTurnCheck {
            binding: &self.binding,
            expected_head: self.expected_head,
            message_id: &self.message_id,
            message_digest: self.message_digest,
            provider: &self.provider,
            model: &self.model,
            purpose: self.purpose,
        };
        if !valid_recall_turn(&turn, route.route) {
            return Err(denied());
        }
        let mount = PersonalRecallMount::from_verified_mount(&self.binding, source, &input.store)?;
        mount.prepare(&turn, route, &input.fact_name, input.authority.as_ref())
    }
}

/// Stable mount names for this authenticated owner and personal instance.
/// A coordinator epoch change leaves the owned memory namespace intact.
pub struct PersonalFactNamespace {
    pub owner: String,
    pub space: String,
}

impl PersonalFactNamespace {
    #[must_use]
    pub fn from_instance(instance: &AssistantInstanceKey) -> Self {
        let scope = &instance.scope;
        let mut identity = b"harw.personal-uia.fact-mount.v1\0".to_vec();
        for field in [
            scope.issuer.as_str().as_bytes(),
            scope.issuer_key_fingerprint.as_slice(),
            scope.tenant.as_str().as_bytes(),
            scope.user_id.as_bytes(),
        ] {
            append_field(&mut identity, field);
        }
        let owner = format!("personal-owner-{}", ContentDigest::of(&identity));
        append_field(&mut identity, instance.instance_id.as_str().as_bytes());
        let space = format!("personal-instance-{}", ContentDigest::of(&identity));
        Self { owner, space }
    }

    fn memory_space<'a>(&'a self, binding: &'a PersonalUiaBinding) -> MemorySpaceRef<'a> {
        MemorySpaceRef {
            scope: MemoryStorageScope::LegacyFacts(FactScope::Project),
            owner: &self.owner,
            space: &self.space,
            storage_node: binding.instance.coordinator.node.as_str(),
        }
    }
}

fn append_field(identity: &mut Vec<u8>, field: &[u8]) {
    identity.extend_from_slice(&(field.len() as u64).to_be_bytes());
    identity.extend_from_slice(field);
}

/// Derive the exact opaque destination binding from current provider
/// configuration and the independently approved instance revision.
///
/// # Errors
/// Rejects an absent provider or unsupported endpoint configuration.
pub fn processor_route_for_config(
    config: &harw_config::ResolvedConfig,
    provider: &ProviderId,
    model: &ModelId,
    config_revision: NonZeroU64,
) -> RuntimeResult<String> {
    Ok(InstalledRoute::read(config, provider, model)?.at(config_revision))
}

/// Whether an approval of `approved` still names the destination of `current`.
/// Both must follow from this configuration, `current` at `config_revision`
/// and `approved` there or at an earlier one. Another provider, model,
/// endpoint, credential reference or routing header never matches.
#[must_use]
pub fn processor_route_unchanged(
    config: &harw_config::ResolvedConfig,
    provider: &ProviderId,
    model: &ModelId,
    config_revision: NonZeroU64,
    current: &str,
    approved: &str,
) -> bool {
    let Ok(route) = InstalledRoute::read(config, provider, model) else {
        return false;
    };
    if route.at(config_revision) != current {
        return false;
    }
    let newest = config_revision.get();
    let oldest = newest.saturating_sub(MAX_ROUTE_REVISIONS - 1).max(1);
    (oldest..=newest)
        .rev()
        .filter_map(NonZeroU64::new)
        .any(|revision| route.at(revision) == approved)
}

/// The configured destination of one model without a revision.
struct InstalledRoute<'a> {
    provider: &'a ProviderId,
    model: &'a ModelId,
    api: &'a str,
    endpoint: String,
    /// Credential reference and routing headers, already in their hashed form.
    policy: Vec<u8>,
}

impl<'a> InstalledRoute<'a> {
    fn read(
        config: &'a harw_config::ResolvedConfig,
        provider: &'a ProviderId,
        model: &'a ModelId,
    ) -> RuntimeResult<Self> {
        let configured = crate::model::installed_personal_uia_provider(config, provider, model)?;
        let endpoint = harw_provider_http::ExactRequestAdmission::effective_endpoint(configured)
            .map_err(|_| denied())?;
        // Hash only configured routing values and references. No credentials are resolved here.
        let mut policy = Vec::new();
        let auth = configured
            .auth
            .as_ref()
            .map(harw_config::SecretRef::as_ref_string);
        append_field(&mut policy, auth.as_deref().unwrap_or_default().as_bytes());
        append_field(
            &mut policy,
            configured
                .auth_header
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
        );
        let headers: std::collections::BTreeMap<_, _> = configured.headers.iter().collect();
        for (name, value) in headers {
            append_field(&mut policy, name.as_bytes());
            append_field(&mut policy, value.as_bytes());
        }
        Ok(Self {
            provider,
            model,
            api: &configured.api,
            endpoint,
            policy,
        })
    }

    fn at(&self, config_revision: NonZeroU64) -> String {
        let endpoint_id = processor_route_id(
            self.provider,
            self.model,
            config_revision.get(),
            self.api,
            &self.endpoint,
        );
        let mut identity = b"harw.personal-uia.recall-processor-policy.v2\0".to_vec();
        append_field(&mut identity, endpoint_id.as_bytes());
        identity.extend_from_slice(&self.policy);
        ContentDigest::of(&identity).to_string()
    }
}

/// Hash the explicit processor route without incorporating a credential.
#[must_use]
pub fn processor_route_id(
    provider: &ProviderId,
    model: &ModelId,
    config_revision: u64,
    api: &str,
    endpoint: &str,
) -> String {
    let mut identity = b"harw.personal-uia.recall-processor.v1\0".to_vec();
    for field in [provider.as_str(), model.as_str(), api, endpoint] {
        append_field(&mut identity, field.as_bytes());
    }
    identity.extend_from_slice(&config_revision.to_be_bytes());
    ContentDigest::of(&identity).to_string()
}

/// Digest the exact bounded projection for an explicitly selected fact.
///
/// The trusted local owner operation must establish authority over the
/// dedicated store before calling this function. Producing the digest is a
/// local read and does not authorize inference or transcript disclosure.
///
/// # Errors
/// Rejects an unrelated mount, unavailable fact or over-limit projection.
pub fn fact_projection_digest(
    binding: &PersonalUiaBinding,
    store: &FactStore,
    fact_name: &str,
) -> RuntimeResult<ContentDigest> {
    let namespace = PersonalFactNamespace::from_instance(&binding.instance.key);
    let source = namespace.memory_space(binding);
    let mount = PersonalRecallMount::from_verified_mount(binding, source, store)?;
    let text = mount
        .facts
        .read_for_processing(
            fact_name,
            FactProcessingRequest {
                execution_node: source.storage_node,
                mode: MemoryProcessingMode::LocalOnly,
                destination: ProcessorDestination::InProcess,
                max_fact_bytes: MAX_FACT_BYTES,
            },
            |_, _| Some(CurrentFactAccess { processor: None }),
        )
        .map_err(|_| denied())?
        .ok_or_else(denied)?;
    fact_text_projection_digest(&text.description, &text.body)
}

/// Digest the exact description and body bytes intended for model disclosure.
/// The stored projection must still match after persistence and revocation
/// checks before the provider can receive it.
///
/// # Errors
/// Rejects a projection larger than the Personal UIA recall limit.
pub fn fact_text_projection_digest(description: &str, body: &str) -> RuntimeResult<ContentDigest> {
    let projection = fact_projection(description, body)?;
    Ok(ContentDigest::of(projection.as_bytes()))
}

fn fact_projection(description: &str, body: &str) -> RuntimeResult<String> {
    if description
        .len()
        .saturating_add(1)
        .saturating_add(body.len())
        > MAX_FACT_BYTES
    {
        return Err(denied());
    }
    Ok(format!("{description}\n{body}"))
}

/// A concrete inference route from trusted provider configuration. The route
/// ID changes if its destination or custody changes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PersonalRecallRoute<'a> {
    pub route: &'a str,
    pub provider: &'a ProviderId,
    pub model: &'a ModelId,
    pub destination: ProcessorDestination<'a>,
}

/// Read-only access to the already mounted, dedicated store for one UIA.
pub struct PersonalRecallMount<'store> {
    binding: &'store PersonalUiaBinding,
    source: MemorySpaceRef<'store>,
    facts: MountedFactSource<'store>,
}

/// Exact memory source, record and destination for one authenticated turn.
pub struct PersonalRecallCheck<'a> {
    pub turn: &'a PersonalTurnCheck<'a>,
    pub source: MemorySpaceRef<'a>,
    pub name: &'a str,
    pub route: PersonalRecallRoute<'a>,
}

/// Independent authority for reading and disclosing a personal fact.
/// A transcript grant alone cannot construct this proof. The authority must
/// also allow a derived reply in this canonical conversation and its reader
/// audience. A processor-only or device-private grant is insufficient.
pub trait PersonalRecallAuthority: Send + Sync {
    /// Returns current read and, where required, processor evidence.
    fn current_access<'a>(&self, check: &PersonalRecallCheck<'a>) -> Option<CurrentFactAccess<'a>>;

    /// Returns a currentness check for this exact fact version and route.
    /// The callback must revalidate source, selector, fact revision, device,
    /// purpose, destination and disclosure grant at actual provider dispatch.
    fn provider_pre_send(
        &self,
        check: &PersonalRecallCheck<'_>,
        fact_digest: ContentDigest,
    ) -> Option<PersonalRecallSendCheck>;

    /// Keep publication or revocation of this exact grant excluded during
    /// the synchronous assistant append. Return the grant's exclusive expiry
    /// so the runtime can check it again after reading the approved bytes.
    /// An absent gate refuses recall.
    fn commit_gate(
        &self,
        _check: &PersonalRecallCheck<'_>,
        _fact_digest: ContentDigest,
    ) -> Option<(PersonalRecallCommitGate, jiff::Timestamp)> {
        None
    }
}

/// One private fact projection admitted against the exact foreground message.
/// The runtime consumes it on that message only.
pub struct PreparedPersonalRecall {
    binding: PersonalUiaBinding,
    expected_head: Cursor,
    message_id: ItemId,
    message_digest: ContentDigest,
    provider: ProviderId,
    model: ModelId,
    purpose: PersonalTurnPurpose,
    remote_route: Option<String>,
    fragment: Fragment,
    provider_check: PersonalRecallSendCheck,
    commit_gate: PersonalRecallCommitGate,
    commit_expires_at: jiff::Timestamp,
}

impl PreparedPersonalRecall {
    pub(super) fn for_turn(
        self,
        turn: &PersonalTurnCheck<'_>,
        processor_route: &str,
    ) -> RuntimeResult<(Fragment, PersonalRecallSendCheck, super::DisclosureCommit)> {
        if !valid_recall_turn(turn, processor_route)
            || jiff::Timestamp::now() >= self.commit_expires_at
            || &self.binding != turn.binding
            || self.expected_head != turn.expected_head
            || &self.message_id != turn.message_id
            || self.message_digest != turn.message_digest
            || &self.provider != turn.provider
            || &self.model != turn.model
            || self.purpose != turn.purpose
            || self.remote_route.as_deref() != Some(processor_route)
        {
            return Err(denied());
        }
        let gate = self.commit_gate;
        let expires_at = self.commit_expires_at;
        let original = self.provider_check;
        let send: PersonalRecallSendCheck = Arc::new(move || {
            jiff::Timestamp::now() < expires_at && original() && jiff::Timestamp::now() < expires_at
        });
        let commit: PersonalRecallCommitGate = Arc::new(move |append| {
            if jiff::Timestamp::now() >= expires_at {
                return Err(recall_commit_denied());
            }
            gate(&mut || {
                // A shared disclosure lock excludes a concurrent withdrawal,
                // but the grant can expire during configuration and fact I/O.
                if jiff::Timestamp::now() >= expires_at {
                    return Err(recall_commit_denied());
                }
                append()
            })
        });
        Ok((self.fragment, send, (commit, expires_at)))
    }
}

impl<'store> PersonalRecallMount<'store> {
    /// Accepts a durable FactStore supplied by the trusted mount resolver.
    /// The resolver must retain control of the private directory ancestry;
    /// the FactStore is the existing plaintext Markdown format.
    ///
    /// # Errors
    /// Rejects different owners, instances, nodes, namespaces and shared stores.
    pub fn from_verified_mount(
        binding: &'store PersonalUiaBinding,
        source: MemorySpaceRef<'store>,
        store: &'store FactStore,
    ) -> RuntimeResult<Self> {
        binding.instance.validate().map_err(|_| denied())?;
        let namespace = PersonalFactNamespace::from_instance(&binding.instance.key);
        if source.owner != namespace.owner
            || source.space != namespace.space
            || source.storage_node != binding.instance.coordinator.node.as_str()
            || source.scope != MemoryStorageScope::LegacyFacts(FactScope::Project)
        {
            return Err(denied());
        }
        let probe = store
            .path_for("personal-recall-mount")
            .map_err(|_| denied())?;
        let facts_directory = probe.parent().ok_or_else(denied)?;
        let mount = facts_directory.parent().ok_or_else(denied)?;
        if mount.file_name().and_then(|name| name.to_str()) != Some(source.space)
            || !facts_directory.is_absolute()
            || !std::fs::canonicalize(facts_directory).is_ok_and(|path| path == facts_directory)
        {
            return Err(denied());
        }
        let facts = MountedFactSource::from_verified_mount(source, store).map_err(|_| denied())?;
        Ok(Self {
            binding,
            source,
            facts,
        })
    }

    /// Prepares one explicitly requested fact. Perform this synchronous disk
    /// operation off the async executor when composing from a hosted request.
    ///
    /// # Errors
    /// Denies unauthorized reads, unavailable facts and absent dispatch grants.
    pub fn prepare<'turn>(
        &'turn self,
        turn: &'turn PersonalTurnCheck<'turn>,
        route: PersonalRecallRoute<'turn>,
        name: &'turn str,
        authority: &dyn PersonalRecallAuthority,
    ) -> RuntimeResult<PreparedPersonalRecall> {
        let check = PersonalRecallCheck {
            turn,
            source: self.source,
            name,
            route,
        };
        let fragment = self
            .read_for_processing(turn, route, name, |_, _, _, _| {
                authority.current_access(&check)
            })?
            .ok_or_else(denied)?;
        let fragment_digest = fragment.digest;
        let provider_check = authority
            .provider_pre_send(&check, fragment_digest)
            .ok_or_else(denied)?;
        let (commit_gate, commit_expires_at) = authority
            .commit_gate(&check, fragment_digest)
            .ok_or_else(denied)?;
        if jiff::Timestamp::now() >= commit_expires_at {
            return Err(denied());
        }
        Ok(PreparedPersonalRecall {
            binding: turn.binding.clone(),
            expected_head: turn.expected_head,
            message_id: turn.message_id.clone(),
            message_digest: turn.message_digest,
            provider: turn.provider.clone(),
            model: turn.model.clone(),
            purpose: turn.purpose,
            remote_route: match route.destination {
                ProcessorDestination::RemoteInference(processor) => {
                    Some(processor.route.to_owned())
                }
                ProcessorDestination::InProcess => None,
            },
            fragment,
            provider_check,
            commit_gate,
            commit_expires_at,
        })
    }

    /// Reads one explicitly selected fact with current read and disclosure
    /// grants for the particular turn and destination. The authority callback
    /// must verify the exact caller, source, selector and processing route.
    /// A caller must still admit the returned fragment and recheck disclosure
    /// at actual inference dispatch.
    ///
    /// # Errors
    /// Fails closed for stale grants, unsupported routes and over-limit facts.
    pub fn read_for_processing<'turn>(
        &'turn self,
        turn: &'turn PersonalTurnCheck<'turn>,
        route: PersonalRecallRoute<'turn>,
        name: &str,
        mut current_access: impl FnMut(
            &PersonalTurnCheck<'turn>,
            MemorySpaceRef<'turn>,
            &str,
            PersonalRecallRoute<'turn>,
        ) -> Option<CurrentFactAccess<'turn>>,
    ) -> RuntimeResult<Option<Fragment>> {
        if !valid_recall_turn(turn, route.route)
            || turn.binding != self.binding
            || turn.provider != route.provider
            || turn.model != route.model
        {
            return Err(denied());
        }
        let mode = match route.destination {
            ProcessorDestination::InProcess => MemoryProcessingMode::LocalOnly,
            ProcessorDestination::RemoteInference(processor)
                if processor.route == route.route
                    && processor.provider == route.provider
                    && processor.model == route.model =>
            {
                MemoryProcessingMode::PermitAuthorizedRemoteInference
            }
            ProcessorDestination::RemoteInference(_) => return Err(denied()),
        };
        let text = self
            .facts
            .read_for_processing(
                name,
                FactProcessingRequest {
                    execution_node: self.binding.instance.coordinator.node.as_str(),
                    mode,
                    destination: route.destination,
                    max_fact_bytes: MAX_FACT_BYTES,
                },
                |source, name| current_access(turn, source, name, route),
            )
            .map_err(|_| denied())?;
        let Some(text) = text else {
            return Ok(None);
        };
        let body = fact_projection(&text.description, &text.body)?;
        Ok(Some(Fragment {
            label: FragmentLabel::try_new(PERSONAL_RECALL_SECTION).map_err(|_| denied())?,
            section: SectionName::try_new(PERSONAL_RECALL_SECTION).map_err(|_| denied())?,
            trust: TrustClass::Data,
            stability: Stability::Fresh,
            origin: FragmentOrigin {
                provider: "runtime.personal-recall".to_owned(),
                namespace: PersonalFactNamespace::from_instance(&self.binding.instance.key).space,
                produced_at: jiff::Timestamp::now(),
            },
            cost: CostEstimate((body.len() as u32).div_ceil(4)),
            digest: ContentDigest::of(body.as_bytes()),
            body,
        }))
    }
}

fn denied() -> RuntimeError {
    RuntimeError::Trust {
        detail: "personal recall is unavailable for this source and processing route".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;
    use std::sync::atomic::{AtomicBool, Ordering};

    use harw_core::turn_loop::PersonalTurnPurpose;
    use harw_memory::routing::{RemoteProcessingAuthority, RemoteProcessor};
    use harw_memory::{Fact, FactType};
    use harw_protocol::session_wire::Cursor;
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceRef, AssistantScope, CoordinatorRef, DefinitionRef,
    };
    use harw_types::{ItemId, NodeId, SessionId, TenantId};
    use time::OffsetDateTime;

    use super::*;

    struct FixtureAuthority {
        live: Arc<AtomicBool>,
        digest: ContentDigest,
    }

    impl PersonalRecallAuthority for FixtureAuthority {
        fn current_access<'a>(
            &self,
            check: &PersonalRecallCheck<'a>,
        ) -> Option<CurrentFactAccess<'a>> {
            let ProcessorDestination::RemoteInference(processor) = check.route.destination else {
                return None;
            };
            if check.name != "approved-fact"
                || processor.route != "approved-route"
                || !self.live.load(Ordering::Acquire)
            {
                return None;
            }
            Some(CurrentFactAccess {
                processor: Some(RemoteProcessingAuthority::from_verified_route(
                    check.source,
                    check.source.storage_node,
                    processor,
                )),
            })
        }

        fn provider_pre_send(
            &self,
            _check: &PersonalRecallCheck<'_>,
            fact_digest: ContentDigest,
        ) -> Option<PersonalRecallSendCheck> {
            if self.digest != fact_digest {
                return None;
            }
            let live = Arc::clone(&self.live);
            Some(Arc::new(move || live.load(Ordering::Acquire)))
        }

        fn commit_gate(
            &self,
            check: &PersonalRecallCheck<'_>,
            digest: ContentDigest,
        ) -> Option<(PersonalRecallCommitGate, jiff::Timestamp)> {
            let current = self.provider_pre_send(check, digest)?;
            let gate: PersonalRecallCommitGate = Arc::new(move |append| {
                if !current() {
                    return Err(recall_commit_denied());
                }
                append()
            });
            Some((gate, jiff::Timestamp::MAX))
        }
    }

    fn installed_route(
        provider: &ProviderId,
        model: &ModelId,
    ) -> Result<harw_config::ResolvedConfig, Box<dyn std::error::Error>> {
        let mut config = harw_config::ResolvedConfig::default();
        config.models.insert(
            model.as_str().to_owned(),
            serde_json::from_value(serde_json::json!({
                "id": model.as_str(),
                "provider": provider.as_str(),
            }))
            .map_err(|_| "invalid synthetic model fixture")?,
        );
        config.providers.insert(
            provider.as_str().to_owned(),
            serde_json::from_value(serde_json::json!({
                "name": provider.as_str(),
                "api": "openai-chat",
                "base_url": "https://fixture.invalid/v1",
                "auth": "env:SYNTHETIC_OLD_REFERENCE",
                "auth_header": "bearer",
                "headers": {"x-routing-cell": "one", "x-routing-partition": "private"}
            }))
            .map_err(|_| "invalid synthetic provider fixture")?,
        );
        Ok(config)
    }

    #[test]
    fn processor_policy_binds_routing_headers_and_credential_reference_without_order_dependence()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = ProviderId::from("fixture");
        let model = ModelId::from("private-model");
        let config = installed_route(&provider, &model)?;

        let route = |config: &harw_config::ResolvedConfig| {
            processor_route_for_config(config, &provider, &model, NonZeroU64::MIN)
        };
        let approved = route(&config)?;
        let legacy = processor_route_id(
            &provider,
            &model,
            1,
            "openai-chat",
            "https://fixture.invalid/v1",
        );
        assert!(approved != legacy);
        let mut reordered = config.clone();
        let same = reordered
            .providers
            .get_mut(provider.as_str())
            .ok_or("provider fixture missing")?;
        same.headers.clear();
        same.headers
            .insert("x-routing-partition".to_owned(), "private".to_owned());
        same.headers
            .insert("x-routing-cell".to_owned(), "one".to_owned());
        assert!(route(&reordered)? == approved);

        let mut changed = config.clone();
        let entry = changed
            .providers
            .get_mut(provider.as_str())
            .ok_or("provider fixture missing")?;
        entry
            .headers
            .insert("x-routing-cell".to_owned(), "two".to_owned());
        assert!(route(&changed)? != approved);

        let mut changed = config.clone();
        let entry = changed
            .providers
            .get_mut(provider.as_str())
            .ok_or("provider fixture missing")?;
        entry.auth = Some(harw_config::SecretRef::Env(
            "SYNTHETIC_NEW_REFERENCE".to_owned(),
        ));
        assert!(route(&changed)? != approved);
        let entry = changed
            .providers
            .get_mut(provider.as_str())
            .ok_or("provider fixture missing")?;
        entry.enabled = false;
        assert!(route(&changed).is_err());
        Ok(())
    }

    #[test]
    fn an_approved_route_outlasts_revisions_of_the_same_destination()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = ProviderId::from("fixture");
        let model = ModelId::from("private-model");
        let config = installed_route(&provider, &model)?;
        let route = |config: &harw_config::ResolvedConfig, revision: NonZeroU64| {
            processor_route_for_config(config, &provider, &model, revision)
        };
        let now = NonZeroU64::new(3).ok_or("revision")?;
        let approved = route(&config, NonZeroU64::MIN)?;
        let current = route(&config, now)?;
        assert!(approved != current);

        // Other records store this value, so its form must not change.
        let v1 = processor_route_id(
            &provider,
            &model,
            1,
            "openai-chat",
            &harw_provider_http::ExactRequestAdmission::effective_endpoint(
                config
                    .providers
                    .get(provider.as_str())
                    .ok_or("provider fixture missing")?,
            )
            .map_err(|_| "synthetic endpoint")?,
        );
        let mut identity = b"harw.personal-uia.recall-processor-policy.v2\0".to_vec();
        for field in [
            v1.as_str(),
            "env:SYNTHETIC_OLD_REFERENCE",
            "bearer",
            "x-routing-cell",
            "one",
            "x-routing-partition",
            "private",
        ] {
            identity.extend_from_slice(&(field.len() as u64).to_be_bytes());
            identity.extend_from_slice(field.as_bytes());
        }
        assert!(approved == ContentDigest::of(&identity).to_string());

        let unchanged = |config: &harw_config::ResolvedConfig, current: &str, approved: &str| {
            processor_route_unchanged(config, &provider, &model, now, current, approved)
        };
        assert!(unchanged(&config, &current, &approved));
        assert!(unchanged(&config, &current, &current));
        assert!(!unchanged(&config, &approved, &approved));
        assert!(!unchanged(&config, &current, &v1));
        let later = route(&config, NonZeroU64::new(4).ok_or("revision")?)?;
        assert!(!unchanged(&config, &current, &later));

        // The search ends, also without a match.
        let last = route(&config, NonZeroU64::MAX)?;
        assert!(!processor_route_unchanged(
            &config,
            &provider,
            &model,
            NonZeroU64::MAX,
            &last,
            "unknown-route",
        ));

        let other = ModelId::from("other-model");
        let mut both = config.clone();
        let added = installed_route(&provider, &other)?;
        both.models.extend(added.models);
        let moved = processor_route_for_config(&both, &provider, &other, now)?;
        assert!(!processor_route_unchanged(
            &both, &provider, &other, now, &moved, &approved,
        ));

        let changes: [fn(&mut harw_config::ProviderToml); 3] = [
            |entry| entry.base_url = "https://elsewhere.invalid/v1".to_owned(),
            |entry| {
                entry.auth = Some(harw_config::SecretRef::Env(
                    "SYNTHETIC_NEW_REFERENCE".to_owned(),
                ));
            },
            |entry| {
                entry
                    .headers
                    .insert("x-routing-cell".to_owned(), "two".to_owned());
            },
        ];
        for change in changes {
            let mut changed = config.clone();
            change(
                changed
                    .providers
                    .get_mut(provider.as_str())
                    .ok_or("provider fixture missing")?,
            );
            let moved = route(&changed, now)?;
            assert!(!unchanged(&changed, &moved, &approved));
            assert!(!unchanged(&changed, &current, &approved));
        }
        let mut disabled = config.clone();
        disabled
            .providers
            .get_mut(provider.as_str())
            .ok_or("provider fixture missing")?
            .enabled = false;
        assert!(!unchanged(&disabled, &current, &approved));
        Ok(())
    }

    #[test]
    fn personal_recall_reads_only_a_currently_approved_bounded_fact()
    -> Result<(), Box<dyn std::error::Error>> {
        let node = NodeId::try_from_str("recall-node")?;
        let binding = PersonalUiaBinding {
            instance: AssistantInstanceRef {
                key: AssistantInstanceKey {
                    scope: AssistantScope {
                        issuer: node.clone(),
                        issuer_key_fingerprint: [1; 32],
                        tenant: TenantId::from_str("recall-tenant"),
                        user_id: "recall-owner".to_owned(),
                    },
                    instance_id: AssistantInstanceId::parse("recall-instance")?,
                },
                coordinator: CoordinatorRef {
                    node,
                    key_fingerprint: [2; 32],
                    epoch: NonZeroU64::MIN,
                },
            },
            canonical_session: SessionId::new(),
            definition: DefinitionRef {
                id: "recall-definition".to_owned(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"definition"),
            },
            config_revision: NonZeroU64::MIN,
        };
        let namespace = PersonalFactNamespace::from_instance(&binding.instance.key);
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?.join(&namespace.space);
        let store = Arc::new(FactStore::open(root, FactScope::Project)?);
        let mut fact = Fact {
            name: "approved-fact".to_owned(),
            description: "Approved description".to_owned(),
            fact_type: FactType::Fact,
            scope: FactScope::Project,
            created: OffsetDateTime::UNIX_EPOCH,
            updated: OffsetDateTime::UNIX_EPOCH,
            confidence: 1.0,
            sources: vec!["local-only provenance".to_owned()],
            tags: vec!["local-only tag".to_owned()],
            body: "A durable personal fact".to_owned(),
        };
        store.write(&fact)?;
        fact.name = "oversized-fact".to_owned();
        fact.body = "x".repeat(MAX_FACT_BYTES + 1);
        store.write(&fact)?;

        let space = MemorySpaceRef {
            scope: MemoryStorageScope::LegacyFacts(FactScope::Project),
            owner: &namespace.owner,
            space: &namespace.space,
            storage_node: binding.instance.coordinator.node.as_str(),
        };
        let mount = PersonalRecallMount::from_verified_mount(&binding, space, &store)?;
        let foreign = FactStore::open(directory.path().join("foreign"), FactScope::Project)?;
        assert!(PersonalRecallMount::from_verified_mount(&binding, space, &foreign).is_err());
        let mut other = binding.clone();
        other.instance.key.instance_id = AssistantInstanceId::parse("other-instance")?;
        assert!(PersonalRecallMount::from_verified_mount(&other, space, &store).is_err());
        let provider = ProviderId::from("recall-provider");
        let model = ModelId::from("recall-model");
        let message = ItemId::new();
        let turn = PersonalTurnCheck {
            binding: &binding,
            expected_head: Cursor::start(1),
            message_id: &message,
            message_digest: ContentDigest::of(b"recall this"),
            provider: &provider,
            model: &model,
            purpose: PersonalTurnPurpose::Converse,
        };
        let processor = RemoteProcessor {
            route: "approved-route",
            provider: &provider,
            model: &model,
        };
        let route = PersonalRecallRoute {
            route: processor.route,
            provider: &provider,
            model: &model,
            destination: ProcessorDestination::RemoteInference(processor),
        };
        assert!(
            mount
                .read_for_processing(&turn, route, "approved-fact", |_, _, _, _| None)
                .is_err()
        );
        assert!(
            mount
                .read_for_processing(&turn, route, "approved-fact", |_, _, _, _| {
                    Some(CurrentFactAccess { processor: None })
                })
                .is_err()
        );

        let approve = |source| CurrentFactAccess {
            processor: Some(RemoteProcessingAuthority::from_verified_route(
                source,
                space.storage_node,
                processor,
            )),
        };
        let mut checks = 0;
        let revoked =
            mount.read_for_processing(&turn, route, "approved-fact", |_, source, _, _| {
                checks += 1;
                (checks == 1).then(|| approve(source))
            });
        assert!(revoked.is_err());
        assert_eq!(checks, 2);

        let selected = |_: &PersonalTurnCheck<'_>, source, name: &str, requested| {
            (source == space && name == "approved-fact" && requested == route)
                .then(|| approve(source))
        };
        let wrong_route = PersonalRecallRoute {
            route: "another-route",
            ..route
        };
        assert!(
            mount
                .read_for_processing(&turn, wrong_route, "approved-fact", selected)
                .is_err()
        );
        assert!(
            mount
                .read_for_processing(&turn, route, "oversized-fact", |_, source, _, _| {
                    Some(approve(source))
                })
                .is_err()
        );

        let fragment = mount
            .read_for_processing(&turn, route, "approved-fact", selected)?
            .ok_or("approved fact missing")?;
        assert_eq!(fragment.trust, TrustClass::Data);
        assert_eq!(fragment.section.as_str(), PERSONAL_RECALL_SECTION);
        assert!(fragment.body.contains("A durable personal fact"));
        assert!(!fragment.body.contains("local-only"));
        assert_eq!(
            fact_projection_digest(&binding, &store, "approved-fact")?,
            fragment.digest,
        );
        assert_eq!(
            fact_text_projection_digest("Approved description", "A durable personal fact\n")?,
            fragment.digest,
        );
        assert!(fact_projection_digest(&binding, &store, "oversized-fact").is_err());

        let live = Arc::new(AtomicBool::new(true));
        let authority = FixtureAuthority {
            live: Arc::clone(&live),
            digest: fragment.digest,
        };
        let requested = mount.prepare(&turn, route, "approved-fact", &authority)?;
        let moved = PersonalTurnCheck {
            expected_head: Cursor::start(2),
            ..turn
        };
        assert!(requested.for_turn(&moved, "approved-route").is_err());
        let requested = mount.prepare(&turn, route, "approved-fact", &authority)?;
        assert!(requested.for_turn(&turn, "other-route").is_err());
        let requested = mount.prepare(&turn, route, "approved-fact", &authority)?;
        let (projection, dispatch, (commit, _)) = requested.for_turn(&turn, "approved-route")?;
        assert_eq!(projection.digest, fragment.digest);
        assert!(dispatch());
        live.store(false, Ordering::Release);
        assert!(!dispatch());
        let writes = std::cell::Cell::new(0);
        assert!(
            commit(&mut || {
                writes.set(writes.get() + 1);
                Ok(())
            })
            .is_err()
        );
        assert_eq!(writes.get(), 0);

        live.store(true, Ordering::Release);
        let bound = BoundPersonalRecall {
            binding: binding.clone(),
            expected_head: turn.expected_head,
            message_id: message.clone(),
            message_digest: turn.message_digest,
            provider: provider.clone(),
            model: model.clone(),
            purpose: turn.purpose,
            processor_route: route.route.to_owned(),
        };
        let requested = bound.prepare(PersonalRecallInput {
            fact_name: "approved-fact".to_owned(),
            store: Arc::clone(&store),
            authority: Arc::new(authority),
        })?;
        let (_, dispatch, (commit, _)) = requested.for_turn(&turn, route.route)?;
        assert!(dispatch());
        fact.name = "approved-fact".to_owned();
        fact.body = "Changed after preparation".to_owned();
        store.write(&fact)?;
        assert!(!dispatch());
        assert!(
            commit(&mut || {
                writes.set(writes.get() + 1);
                Ok(())
            })
            .is_err()
        );
        assert_eq!(writes.get(), 0);
        Ok(())
    }
}
