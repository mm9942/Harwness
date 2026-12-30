//! Native model product compatibility for the compiler's link step.
//!
//! A pack describes immutable code and optional data. The build supplies a
//! trusted digest, actual function pointers and the exact bytes separately.
//! This layer never calls a factory or grants runner features, rights, storage
//! or tools. Identity, admission, state and leases belong to the host at run
//! time. Keep this contract independent of CLI and model runtime dependencies.

use harw_agent_artifact::{ArtifactDigest, canonical_json};
use harw_agent_dsl::ids::{DefinitionId, Version};
use serde::{Deserialize, Serialize};
mod hosted;
pub mod relations;
pub mod relation_pack;
pub mod signal_graph;
pub mod signal_planes;
pub mod memory_context_pack;
pub mod advisory_pack;
pub mod command_cognition_junction;
pub use hosted::{
    HostedProduct, MAX_MODEL_HOST_BYTES, MAX_MODEL_IR_BYTES, MAX_MODEL_PACK_BYTES,
    MAX_MODEL_WEIGHTS_BYTES, assemble_hosted_product,
};

/// The only wire schema implemented here. Unknown versions fail at decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PackSchema {
    #[serde(rename = "harwness.model-pack/v1")]
    V1,
}

/// Typed observation channels. None of these are an access grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Capability {
    WorkAdvice,
    MemoryReview,
    ContextReview,
}

/// Compiler ABI families. The exact input/output contract is also byte-pinned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelAbi {
    WorkStateV1,
    RecallMetadataV1,
    SessionContextV1,
}

impl ModelAbi {
    fn capability(self) -> Capability {
        match self {
            Self::WorkStateV1 => Capability::WorkAdvice,
            Self::RecallMetadataV1 => Capability::MemoryReview,
            Self::SessionContextV1 => Capability::ContextReview,
        }
    }
}

/// One immutable entry in the product. Both hashes are BLAKE3 over exact
/// bytes, using the compiler's existing artifact digest wire representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Component {
    pub capability: Capability,
    pub abi: ModelAbi,
    pub interface: ArtifactDigest,
    pub implementation: ArtifactDigest,
}

/// The host verifies any required signatures before supplying an external
/// mapping. A content digest alone does not authenticate its publisher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Storage {
    Embedded,
    External,
}

/// Optional immutable weights shared by the product.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Weights {
    pub storage: Storage,
    pub digest: ArtifactDigest,
}

/// Portable, untrusted metadata. Components are unique and sorted in
/// [`Capability`] declaration order. No path, symbol or command interpolation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPack {
    pub schema: PackSchema,
    pub product: DefinitionId,
    pub version: Version,
    pub target: String,
    pub components: Vec<Component>,
    #[serde(default, deserialize_with = "present_weights", skip_serializing_if = "Option::is_none")]
    pub weights: Option<Weights>,
}

// Only omission means code-only. Explicit null must not canonicalize to absence.
fn present_weights<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Weights>, D::Error> {
    Weights::deserialize(d).map(Some)
}

/// A trusted build input, deliberately without deserialization. Register only
/// entries compiled for this target. The implementation hash comes from the
/// selected build artifact, never from the candidate manifest. The bare
/// factory signature accommodates a host's CompiledWorkFactory without
/// capturing a session or depending on its concrete scope and result types.
pub struct CompiledComponent<S, R> {
    pub abi: ModelAbi,
    pub interface: &'static [u8],
    pub implementation: ArtifactDigest,
    pub factory: fn(S) -> R,
}

/// No weight bytes, scopes or factory addresses enter the serialized pack.
/// The host retains the verified borrow for as long as the link is used.
pub struct ModelLink<'a, S, R> {
    digest: ArtifactDigest,
    components: Vec<(Component, &'a CompiledComponent<S, R>)>,
    weights: Option<(Weights, &'a [u8])>,
}

impl<'a, S, R> ModelLink<'a, S, R> {
    /// Add this digest to native cache inputs when linking this product.
    #[must_use]
    pub fn digest(&self) -> ArtifactDigest {
        self.digest
    }

    /// The caller still has to perform its own live admission before use.
    #[must_use]
    pub fn component(&self, capability: Capability) -> Option<&'a CompiledComponent<S, R>> {
        self.components
            .iter()
            .find(|(spec, _)| spec.capability == capability)
            .map(|(_, entry)| *entry)
    }

    /// Return the immutable provider pins selected by the independently
    /// reviewed manifest. A runtime package must match these pins even if
    /// the provider supplied different bytes to a later registration step.
    #[must_use]
    pub fn descriptor(&self, capability: Capability) -> Option<(Component, Option<Weights>)> {
        self.components.iter()
            .find(|(spec, _)| spec.capability == capability)
            .map(|(spec, _)| (*spec, self.weights.map(|(pin, _)| pin)))
    }

    /// Exact data checked by the linker. Absence is for code-only products.
    /// NativeModel::start still requires nonempty verified weight bytes.
    #[must_use]
    pub fn weights(&self) -> Option<(Storage, &'a [u8])> {
        self.weights.map(|(pin, bytes)| (pin.storage, bytes))
    }
}

/// A refused product. Errors carry no private bytes or producer strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
    Contract,
    Missing(Capability),
    Forbidden(Capability),
    Manifest,
    Product,
    Target,
    Components,
    Abi,
    Interface,
    Implementation,
    Weights,
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "incompatible native model pack ({self:?})")
    }
}

impl std::error::Error for LinkError {}

impl ModelPack {
    /// Digest of the canonical manifest, including all interface, build and
    /// weight pins. Useful when preparing a trusted release inventory.
    ///
    /// # Errors
    /// Returns [`LinkError::Manifest`] if serialization fails.
    pub fn digest(&self) -> Result<ArtifactDigest, LinkError> {
        let value = serde_json::to_value(self).map_err(|_| LinkError::Manifest)?;
        Ok(ArtifactDigest::of(&canonical_json(&value)))
    }


    fn check_manifest(
        &self,
        expected: ArtifactDigest,
        target: &str,
        weights: Option<(Storage, &[u8])>,
    ) -> Result<(), LinkError> {
        if self.digest()? != expected {
            return Err(LinkError::Manifest);
        }
        check_product_inputs(
            &self.product, &self.version, &self.target, target, self.weights, weights,
        )
    }

    /// Bind exactly the advertised component set. Supply the expected pin
    /// from the independently reviewed build configuration. Never compute
    /// that argument from an untrusted pack at verification time.
    ///
    /// # Errors
    /// Fails closed for any mismatch, even for a correctly pinned manifest.
    pub fn link<'a, S, R>(
        &self,
        expected: ArtifactDigest,
        target: &str,
        compiled: &'a [CompiledComponent<S, R>],
        weights: Option<(Storage, &'a [u8])>,
    ) -> Result<ModelLink<'a, S, R>, LinkError> {
        self.check_manifest(expected, target, weights)?;
        if compiled.is_empty()
            || compiled.len() != self.components.len()
            || !self
                .components
                .iter()
                .map(|c| c.capability)
                .is_sorted_by(|a, b| a < b)
        {
            return Err(LinkError::Components);
        }
        let mut components = Vec::with_capacity(compiled.len());
        for spec in &self.components {
            if spec.abi.capability() != spec.capability {
                return Err(LinkError::Abi);
            }
            let entry = compiled
                .iter()
                .find(|c| c.abi == spec.abi)
                .ok_or(LinkError::Components)?;
            if entry.interface.is_empty() || ArtifactDigest::of(entry.interface) != spec.interface {
                return Err(LinkError::Interface);
            }
            if entry.implementation.as_bytes() == &[0; 32]
                || entry.implementation != spec.implementation
            {
                return Err(LinkError::Implementation);
            }
            components.push((*spec, entry));
        }
        Ok(ModelLink {
            digest: expected,
            components,
            weights: self.weights.zip(weights).map(|(pin, (_, bytes))| (pin, bytes)),
        })
    }
}

/// Consumer contract, pinned independently of the provider manifest. The
/// owner is the digest of the *consuming* agent artifact. A pack alone is
/// never evidence of a consumer, or of permission to use a running model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelIr {
    pub schema: ModelSchema,
    pub owner: ArtifactDigest,
    pub pack: ArtifactDigest,
    pub work_advice: Requirement,
    pub work_guard: WorkGuard,
    pub memory_review: Requirement,
    pub context_review: Requirement,
    pub weights: Requirement,
}

/// Minimum live admission required by the consumer. A turn-bound product
/// must never be downgraded to a job-only diagnostic review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkGuard {
    Forbidden,
    LiveClaimV1,
    HostedTurnV1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelSchema {
    #[serde(rename = "harwness.model-ir/v1")]
    V1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Requirement {
    Required,
    Optional,
    Forbidden,
}

/// A trusted host observation. Absence of an optional provider can skip
/// registration only when nobody requested it. Other states are refusals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Available,
    NotInstalled,
    Disabled,
    Unavailable,
    Unknown,
}

impl Requirement {
    /// Returns whether to use the provider. A demand cannot override a ban.
    ///
    /// # Errors
    /// The observed state is retained on refusal, including a forbidden
    /// supplied provider and an unavailable demanded optional provider.
    pub fn resolve(self, demanded: bool, state: Availability) -> Result<bool, Availability> {
        match (self, demanded, state) {
            (Self::Forbidden | Self::Optional, false, Availability::NotInstalled) => Ok(false),
            (Self::Required | Self::Optional, _, Availability::Available) => Ok(true),
            _ => Err(state),
        }
    }
}

/// Non-wire proof of an exact consumer contract and all linked providers.
pub struct CompiledModel<'a, S, R> {
    contract: ModelIr,
    link: ModelLink<'a, S, R>,
    signal_profile: signal_graph::BoundProfile,
}

impl<'a, S, R> CompiledModel<'a, S, R> {
    #[must_use]
    pub fn contract(&self) -> ModelIr {
        self.contract
    }

    #[must_use]
    pub fn link(&self) -> &ModelLink<'a, S, R> {
        &self.link
    }

    /// Compiler-owned default for exactly these linked providers, not a
    /// running model or permission to schedule/activate any strand.
    #[must_use]
    pub fn signal_profile(&self) -> &signal_graph::BoundProfile { &self.signal_profile }
}

impl ModelIr {
    /// Canonical release pin, covering the owner, product and obligations.
    ///
    /// # Errors
    /// Invalid serialized contract.
    pub fn digest(&self) -> Result<ArtifactDigest, LinkError> {
        let value = serde_json::to_value(self).map_err(|_| LinkError::Contract)?;
        Ok(ArtifactDigest::of(&canonical_json(&value)))
    }

    /// Check every consumer edge before producing a link. The release pin,
    /// target and compiled inputs come from the trusted build, never the IR.
    ///
    /// # Errors
    /// Refuses unpinned consumers, missing, forbidden or mismatched providers.
    pub fn compile<'a, S, R>(
        &self,
        expected: ArtifactDigest,
        pack: &ModelPack,
        target: &str,
        compiled: &'a [CompiledComponent<S, R>],
        weights: Option<(Storage, &'a [u8])>,
    ) -> Result<CompiledModel<'a, S, R>, LinkError> {
        if self.digest()? != expected
            || self.owner.as_bytes() == &[0; 32]
            || (self.work_advice == Requirement::Forbidden) != (self.work_guard == WorkGuard::Forbidden)
        {
            return Err(LinkError::Contract);
        }
        let link = pack.link(self.pack, target, compiled, weights)?;
        let observed = |present| {
            if present { Availability::Available } else { Availability::NotInstalled }
        };
        for (capability, requirement) in [
            (Capability::WorkAdvice, self.work_advice),
            (Capability::MemoryReview, self.memory_review),
            (Capability::ContextReview, self.context_review),
        ] {
            let present = link.component(capability).is_some();
            requirement.resolve(false, observed(present)).map_err(|_| {
                if present { LinkError::Forbidden(capability) } else { LinkError::Missing(capability) }
            })?;
        }
        self.weights.resolve(false, observed(link.weights().is_some()))
            .map_err(|_| LinkError::Weights)?;
        let signal_profile = self.bound_signal_profile(&link)?;
        Ok(CompiledModel { contract: *self, link, signal_profile })
    }
}


impl ModelIr {
    fn bound_signal_profile<S, R>(&self, link: &ModelLink<'_, S, R>)
        -> Result<signal_graph::BoundProfile, LinkError> {
        use signal_graph::{BoundProfile, HostBudgetKind, Installed, Processing, ProductStrand, StrandKind};
        let mut selected = Vec::with_capacity(link.components.len());
        for (spec, compiled) in &link.components {
            let (kind, domain, requirement, budget, processing) = match spec.abi {
                ModelAbi::WorkStateV1 => {
                    let budget = match self.work_guard {
                        WorkGuard::HostedTurnV1 => HostBudgetKind::HostedWorkV1,
                        WorkGuard::LiveClaimV1 => HostBudgetKind::LiveClaimWorkV1,
                        WorkGuard::Forbidden => return Err(LinkError::Contract),
                    };
                    let processing = if self.work_guard == WorkGuard::HostedTurnV1
                        && compiled.interface == WORK_INTERFACE_V1 && link.weights().is_some() {
                        Processing::Hybrid
                    } else { Processing::Unspecified };
                    (StrandKind::WorkState, &b"harwness.signal-graph/work-state"[..],
                        self.work_advice, budget, processing)
                },
                ModelAbi::RecallMetadataV1 => (
                    StrandKind::Recall, &b"harwness.signal-graph/recall-metadata"[..], self.memory_review,
                    HostBudgetKind::RecallReviewV1, Processing::Unspecified),
                ModelAbi::SessionContextV1 => (
                    StrandKind::Relevance, &b"harwness.signal-graph/session-context"[..], self.context_review,
                    HostBudgetKind::SessionContextReviewV1, Processing::Unspecified),
            };
            selected.push(ProductStrand {
                installed: Installed::single_abi(kind, domain, compiled.interface, link.digest(), processing),
                requirement, budget_owner: budget,
            });
        }
        BoundProfile::from_product(self.owner, &selected).map_err(|_| LinkError::Contract)
    }
}

/// Pin both the typed review and the verified constructor. A pack for a
/// legacy loader returning a running model must be reviewed and repinned.
pub const WORK_INTERFACE_V1: &[u8] =
    b"harwness.work-state/v1:NativeWorkState->NativeWorkAdvice;factory/v1:VerifiedPackage->ErasedWorkEngine";

impl ModelIr {
    /// Preflight the reviewed source before the generated crate may compile
    /// it. The generated Rust entry must additionally resolve all three host
    /// symbols. No synthetic function pointer can satisfy this preflight.
    ///
    /// # Errors
    /// Denies foreign releases, unsupported edges and substituted inputs.
    pub fn check_hosted_product(
        &self,
        release: ArtifactDigest,
        owner: ArtifactDigest,
        pack: &ModelPack,
        target: &str,
        source: &[u8],
        weights: &[u8],
    ) -> Result<(), LinkError> {
        if self.digest()? != release || self.owner != owner || owner.as_bytes() == &[0; 32]
            || self.work_guard != WorkGuard::HostedTurnV1
            || self.work_advice == Requirement::Forbidden
            || self.weights == Requirement::Forbidden
        {
            return Err(LinkError::Contract);
        }
        if self.memory_review == Requirement::Required {
            return Err(LinkError::Missing(Capability::MemoryReview));
        }
        if self.context_review == Requirement::Required {
            return Err(LinkError::Missing(Capability::ContextReview));
        }
        pack.check_manifest(self.pack, target, Some((Storage::Embedded, weights)))?;
        let [entry] = pack.components.as_slice() else {
            return Err(LinkError::Components);
        };
        if entry.capability != Capability::WorkAdvice || entry.abi != ModelAbi::WorkStateV1 {
            return Err(LinkError::Abi);
        }
        if entry.interface != ArtifactDigest::of(WORK_INTERFACE_V1) {
            return Err(LinkError::Interface);
        }
        if source.is_empty() || entry.implementation != ArtifactDigest::of(source) {
            return Err(LinkError::Implementation);
        }
        Ok(())
    }
}


/// Common product identity and exact payload checks. Neither entry point
/// may coerce an ABI from the other contract family.
fn check_product_inputs(
    product: &DefinitionId,
    version: &Version,
    declared_target: &str,
    target: &str,
    declared_weights: Option<Weights>,
    weights: Option<(Storage, &[u8])>,
) -> Result<(), LinkError> {
    if product.kind != "model"
        || u64::from(product.major) != version.0.major
        || ![&product.namespace, &product.name]
            .iter()
            .all(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
    {
        return Err(LinkError::Product);
    }
    if target.is_empty()
        || declared_target != target
        || !target.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(LinkError::Target);
    }
    match (declared_weights, weights) {
        (None, None) => {}
        (Some(spec), Some((storage, bytes)))
            if !bytes.is_empty()
                && spec.storage == storage
                && spec.digest == ArtifactDigest::of(bytes) => {}
        _ => return Err(LinkError::Weights),
    }
    Ok(())
}
