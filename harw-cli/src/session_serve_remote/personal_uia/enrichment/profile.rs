//! Immutable, optional metadata. No loader, credentials or tool access.
use std::{num::NonZeroU64, sync::Arc};
use harw_config::ResolvedConfig;
use harw_model_catalog::{
    ModelRoute, descriptor::{Modality, ModelLifecycle, StructuredOutputSupport},
    profile_for, vendor_mistral::mistral_descriptors,
};
use harw_provider_http::ExactRequestAdmission;
use harw_runtime::personal_recall::processor_route_for_config;
use harw_sandbox::EgressUrl;
use harw_types::{ContentDigest, ModelId, ProviderId};
use super::Ticket;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Release { Ministral3B2512, Ministral8B2512 }

impl Release {
    pub(crate) const fn api_id(self) -> &'static str {
        match self {
            Self::Ministral3B2512 => "ministral-3b-2512",
            Self::Ministral8B2512 => "ministral-8b-2512",
        }
    }
    pub(crate) const fn weights(self) -> (&'static str, &'static str) {
        match self {
            Self::Ministral3B2512 => ("mistralai/Ministral-3-3B-Instruct-2512",
                "d07744a1b69c36ce86636d90ac03c7ca710d40d4"),
            Self::Ministral8B2512 => ("mistralai/Ministral-3-8B-Instruct-2512",
                "d2ff65a33fc5f72d77a65a2bc366feefd44ca320"),
        }
    }
    // Catalog declarations cannot grant authority or increase router ceilings.
    fn catalog_ok(self) -> bool {
        let Some(d) = mistral_descriptors().into_iter().find(|d|
            d.provider.as_str() == "mistral" && d.model.as_str() == self.api_id()
        ) else { return false; };
        let policy = profile_for(d.model.as_str());
        ModelRoute::try_new(&d, &policy).is_ok()
            && d.lifecycle == ModelLifecycle::Ga && d.modalities.contains(Modality::Text)
            && d.capabilities.structured_output == StructuredOutputSupport::JsonSchema
            && d.context_window >= 608 && d.max_output_tokens.is_none_or(|n| n >= 96)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Protocol { ReadPlanV1 }

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Capabilities {
    pub protocol: Protocol,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub text_only: bool,
    pub json_plan: bool,
    pub no_tools: bool,
    pub single_dispatch: bool,
    pub cancellation: bool,
}
impl Capabilities {
    fn sufficient(&self) -> bool {
        self.protocol == Protocol::ReadPlanV1 && self.input_tokens >= 512
            && self.output_tokens >= 96 && self.text_only && self.json_plan
            && self.no_tools && self.single_dispatch && self.cancellation
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Placement {
    MistralApi,
    // Loopback alone cannot establish isolation or identify loaded weights.
    Isolated {
        repository_revision: String,
        manifest: ContentDigest,
        tokenizer: ContentDigest,
        template: ContentDigest,
        confinement_generation: NonZeroU64,
    },
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Identity {
    pub release: Release,
    pub provider: ProviderId,
    pub model: ModelId,
    pub placement: Placement,
    pub config_revision: NonZeroU64,
    pub processor_route: String,
    pub capabilities: Capabilities,
    pub adapter_revision: NonZeroU64,
}

impl Identity {
    fn endpoint_matches(&self, endpoint: &str) -> bool {
        let Ok(url) = EgressUrl::parse(endpoint) else { return false; };
        match &self.placement {
            Placement::MistralApi => self.provider.as_str() == "mistral"
                && self.model.as_str() == self.release.api_id()
                && endpoint == "https://api.mistral.ai/v1",
            Placement::Isolated { repository_revision, .. } =>
                matches!(self.provider.as_str(), "vllm" | "lmstudio")
                && self.model.as_str() == self.release.weights().0
                && repository_revision.as_str() == self.release.weights().1
                && url.host().is_loopback(),
        }
    }

    fn installed(&self, config: &ResolvedConfig) -> bool {
        let Some(p) = config.providers.get(self.provider.as_str()) else { return false; };
        if !p.enabled || p.api != "openai-chat" || p.has_plaintext_secret()
            || p.allow_insecure_lan || self.processor_route.is_empty()
        { return false; }
        let Ok(endpoint) = ExactRequestAdmission::effective_endpoint(p) else { return false; };
        self.endpoint_matches(&endpoint)
            && processor_route_for_config(config, &self.provider, &self.model, self.config_revision)
                .is_ok_and(|actual| actual == self.processor_route)
    }
}

// Trusted adapters publish metadata only. A static manifest also suffices.
pub(crate) trait Specialist: Send + Sync {
    fn identity(&self) -> &Identity;
}
impl Specialist for Identity {
    fn identity(&self) -> &Identity { self }
}

// Independent, nonblocking host snapshot. Check exact authenticated owner,
// purpose and allowed input, config, secrets, pricing, sandbox and live loaded
// artifacts. Unknown or revoked state must return false. Never retain a turn.
pub(crate) trait Owner: Send + Sync {
    fn permits(&self, ticket: &Ticket, exact: &Identity) -> bool;
}

#[derive(Clone)]
pub(crate) struct Selection(Arc<Binding>);
struct Binding {
    identity: Identity,
    ticket: Ticket,
    owner: Arc<dyn Owner>,
}

// Resolve outside the foreground lane. An approved profile is not a turn grant.
pub(crate) struct Prepared(Identity);
impl Prepared {
    pub(crate) fn check(plugin: &dyn Specialist, approved: &Identity,
        config: &ResolvedConfig) -> Option<Self> {
        if plugin.identity() != approved || !approved.capabilities.sufficient()
            || !approved.release.catalog_ok() || !approved.installed(config)
        { return None; }
        Some(Self(approved.clone()))
    }
    pub(crate) fn bind(&self, owner: Arc<dyn Owner>, ticket: &Ticket) -> Option<Selection> {
        if !owner.permits(ticket, &self.0) { return None; }
        Some(Selection(Arc::new(Binding {
            identity: self.0.clone(), ticket: ticket.clone(), owner,
        })))
    }
}
impl Selection {
    pub(crate) fn identity(&self) -> &Identity { &self.0.identity }
    pub(crate) fn same(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
    pub(crate) fn covers(&self, ticket: &Ticket) -> bool {
        self.0.ticket.same(ticket) && self.current()
    }
    pub(crate) fn current(&self) -> bool {
        self.0.owner.permits(&self.0.ticket, &self.0.identity)
    }
    pub(crate) fn matches(&self, config: &ResolvedConfig, provider: &ProviderId,
        model: &ModelId) -> bool {
        let id = self.identity();
        &id.provider == provider && &id.model == model && id.installed(config) && self.current()
    }
}

#[cfg(test)]
fn example(release: Release) -> Identity {
    Identity {
        release, provider: ProviderId::from("mistral"), model: ModelId::from(release.api_id()),
        placement: Placement::MistralApi, config_revision: NonZeroU64::MIN,
        processor_route: "fixture-only".to_owned(), adapter_revision: NonZeroU64::MIN,
        capabilities: Capabilities { protocol: Protocol::ReadPlanV1, input_tokens: 512,
            output_tokens: 96, text_only: true, json_plan: true, no_tools: true,
            single_dispatch: true, cancellation: true },
    }
}

#[cfg(test)]
pub(super) fn fixture_for(ticket: &Ticket, release: Release) -> Selection {
    struct SyntheticOwner;
    impl Owner for SyntheticOwner {
        fn permits(&self, _: &Ticket, _: &Identity) -> bool { true }
    }
    Selection(Arc::new(Binding { identity: example(release),
        ticket: ticket.clone(), owner: Arc::new(SyntheticOwner) }))
}

#[cfg(test)]
pub(super) fn revocable(ticket: &Ticket, allowed: Arc<std::sync::atomic::AtomicBool>) -> Selection {
    struct Gate(Arc<std::sync::atomic::AtomicBool>);
    impl Owner for Gate {
        fn permits(&self, _: &Ticket, _: &Identity) -> bool {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }
    Selection(Arc::new(Binding { identity: example(Release::Ministral3B2512),
        ticket: ticket.clone(), owner: Arc::new(Gate(allowed)) }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn both_releases_are_exact_catalog_candidates() {
        for version in [Release::Ministral3B2512, Release::Ministral8B2512] {
            assert!(version.catalog_ok());
            let mut id = example(version);
            assert!(id.endpoint_matches("https://api.mistral.ai/v1"));
            assert!(!id.endpoint_matches("https://api.mistral.ai.invalid/v1"));
            assert!(!id.endpoint_matches("http://127.0.0.1:8000/v1"));
            id.model = ModelId::from("ministral-3b-latest");
            assert!(!id.endpoint_matches("https://api.mistral.ai/v1"));
        }
    }
    #[test]
    fn local_identity_rejects_foreign_revision_and_remote_fallback() {
        let mut id = example(Release::Ministral3B2512);
        id.provider = ProviderId::from("vllm");
        id.model = ModelId::from(id.release.weights().0);
        id.placement = Placement::Isolated {
            repository_revision: id.release.weights().1.to_owned(),
            manifest: ContentDigest::of(b"synthetic"), tokenizer: ContentDigest::of(b"tok"),
            template: ContentDigest::of(b"template"), confinement_generation: NonZeroU64::MIN,
        };
        assert!(id.endpoint_matches("http://localhost:8000/v1"));
        assert!(!id.endpoint_matches("https://api.mistral.ai/v1"));
        assert!(!id.endpoint_matches("http://192.168.1.2:8000/v1"));
        if let Placement::Isolated { repository_revision, .. } = &mut id.placement {
            *repository_revision = "main".to_owned();
        }
        assert!(!id.endpoint_matches("http://localhost:8000/v1"));
    }
    #[test]
    fn no_shared_identity_across_turns_or_reservations() {
        let key = Ticket::fresh();
        let selected = fixture_for(&key, Release::Ministral3B2512);
        assert!(selected.covers(&key) && selected.same(&selected.clone()));
        assert!(!selected.covers(&Ticket::fresh()));
        assert!(!selected.same(&fixture_for(&key, Release::Ministral3B2512)));
    }
    #[test]
    fn inadequate_contract_is_not_a_specialist() {
        let mut c = example(Release::Ministral8B2512).capabilities;
        assert!(c.sufficient());
        c.no_tools = false;
        assert!(!c.sufficient());
        c.no_tools = true;
        c.output_tokens = 95;
        assert!(!c.sufficient());
    }
    #[test]
    fn approved_profile_can_be_revoked_without_retargeting() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        struct Gate(AtomicBool);
        impl Owner for Gate {
            fn permits(&self, _: &Ticket, id: &Identity) -> bool {
                id.release == Release::Ministral3B2512 && self.0.load(SeqCst)
            }
        }
        let key = Ticket::fresh();
        let gate = Arc::new(Gate(AtomicBool::new(true)));
        let first = Prepared(example(Release::Ministral3B2512));
        let other = Prepared(example(Release::Ministral8B2512));
        let Some(selected) = first.bind(gate.clone(), &key) else { panic!("missing fixture") };
        assert!(other.bind(gate.clone(), &key).is_none());
        assert!(selected.covers(&key));
        gate.0.store(false, SeqCst);
        assert!(!selected.covers(&key));
        assert!(first.bind(gate, &key).is_none());
    }
}
