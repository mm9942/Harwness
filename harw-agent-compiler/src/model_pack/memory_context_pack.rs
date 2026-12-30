//! Purpose-specific V1 product contract for the existing native FeatureRow
//! Memory/Dream adapter. This is neither RecallMetadataV1 nor DirectContextV1.
//! Only the reviewed source, weights and exact feature layout are checked.
//! No caller scope, data access, grant, inference or model-training authority.
use super::{ArtifactDigest, DefinitionId, LinkError, Requirement, Storage, Version, Weights,
    MAX_MODEL_HOST_BYTES, MAX_MODEL_IR_BYTES, MAX_MODEL_PACK_BYTES, MAX_MODEL_WEIGHTS_BYTES,
    canonical_json, check_product_inputs,
    signal_graph::{BoundProfile, HostBudgetKind, Installed, Processing, ProductStrand, StrandKind}};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;

pub const WIDTH: usize = 26;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ContextRole { Memory, Dream }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum FeatureTag {
    Unknown = 0, FactKind = 1, UpdatedUnixNanos = 2, StoredConfidence = 3,
    OfferedRecords = 4, OmittedRecords = 5, UsedRecords = 6,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayoutSchema {
    #[serde(rename = "harwness.memory-context-layout/v1")]
    V1,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryContextLayout {
    pub schema: LayoutSchema,
    pub role: ContextRole,
    pub version: NonZeroU32,
    pub slots: [FeatureTag; WIDTH],
}
impl MemoryContextLayout {
    /// Exact preimage of the existing native bridge Layout::interface.
    /// The typed bridge conversion must compare these bytes before linking.
    #[must_use]
    pub fn interface(&self) -> Vec<u8> {
        let mut bytes = b"harw/native/memory-context/1\0".to_vec();
        bytes.push(match self.role { ContextRole::Memory => 1, ContextRole::Dream => 2 });
        bytes.extend_from_slice(&self.version.get().to_le_bytes());
        bytes.extend(self.slots.iter().map(|s| *s as u8));
        bytes
    }
    pub fn digest(&self) -> Result<ArtifactDigest, LinkError> { digest(self, LinkError::Contract) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IrSchema {
    #[serde(rename = "harwness.memory-context-ir/v1")]
    V1,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PackSchema {
    #[serde(rename = "harwness.memory-context-pack/v1")]
    V1,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryContextIr {
    pub schema: IrSchema,
    pub owner: ArtifactDigest,
    pub role: ContextRole,
    pub layout: ArtifactDigest,
    pub pack: ArtifactDigest,
    pub review: Requirement,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryContextPack {
    pub schema: PackSchema,
    pub product: DefinitionId,
    pub version: Version,
    pub target: String,
    pub interface: ArtifactDigest,
    pub implementation: ArtifactDigest,
    pub weights: Weights,
}
impl MemoryContextIr {
    pub fn digest(&self) -> Result<ArtifactDigest, LinkError> { digest(self, LinkError::Contract) }
}
impl MemoryContextPack {
    pub fn digest(&self) -> Result<ArtifactDigest, LinkError> { digest(self, LinkError::Manifest) }
}
pub(super) fn digest<T: Serialize>(value: &T, err: LinkError) -> Result<ArtifactDigest, LinkError> {
    let v = serde_json::to_value(value).map_err(|_| err)?;
    Ok(ArtifactDigest::of(&canonical_json(&v)))
}
pub(super) fn decode<T: serde::de::DeserializeOwned + Serialize>(bytes: &[u8]) -> Option<T> {
    let typed = serde_json::from_slice::<T>(bytes).ok()?;
    let shape = serde_json::from_slice::<serde_json::Value>(bytes).ok()?;
    (shape.is_object() && shape == serde_json::to_value(&typed).ok()?).then_some(typed)
}

/// Independently selected build inputs. No field taken from model output.
pub struct MemoryContextBuild<'a> {
    pub role: ContextRole,
    pub owner: ArtifactDigest,
    pub release: ArtifactDigest,
    pub layout: ArtifactDigest,
    pub target: &'a str,
    pub implementation: &'a [u8],
    pub weights: &'a [u8],
    pub storage: Storage,
}
pub struct CheckedMemoryContext<'a> {
    role: ContextRole,
    owner: ArtifactDigest,
    release: ArtifactDigest,
    layout: MemoryContextLayout,
    pack: MemoryContextPack,
    weights: &'a [u8],
    signal_profile: BoundProfile,
}
impl<'a> CheckedMemoryContext<'a> {
    pub fn role(&self) -> ContextRole { self.role }
    pub fn owner(&self) -> ArtifactDigest { self.owner }
    pub fn release(&self) -> ArtifactDigest { self.release }
    pub fn layout(&self) -> &MemoryContextLayout { &self.layout }
    pub fn pack(&self) -> &MemoryContextPack { &self.pack }
    pub fn weights(&self) -> &'a [u8] { self.weights }
    pub fn signal_profile(&self) -> &BoundProfile { &self.signal_profile }
}

pub fn assemble_memory_context<'a>(build: MemoryContextBuild<'a>, ir: &[u8],
    manifest: &[u8], declaration: &[u8]) -> Result<CheckedMemoryContext<'a>, LinkError> {
    if ir.len() > MAX_MODEL_IR_BYTES || declaration.len() > MAX_MODEL_IR_BYTES {
        return Err(LinkError::Contract);
    }
    if manifest.len() > MAX_MODEL_PACK_BYTES { return Err(LinkError::Manifest); }
    let contract: MemoryContextIr = decode(ir).ok_or(LinkError::Contract)?;
    if contract.digest()? != build.release || contract.owner != build.owner
        || build.owner.as_bytes() == &[0;32] || contract.role != build.role
        || contract.review == Requirement::Forbidden {
        return Err(LinkError::Contract);
    }
    let layout: MemoryContextLayout = decode(declaration).ok_or(LinkError::Contract)?;
    if layout.role != build.role || contract.layout != build.layout || layout.digest()? != build.layout {
        return Err(LinkError::Interface);
    }
    let pack: MemoryContextPack = decode(manifest).ok_or(LinkError::Manifest)?;
    if pack.digest()? != contract.pack { return Err(LinkError::Manifest); }
    let interface = layout.interface();
    if pack.interface != ArtifactDigest::of(&interface) { return Err(LinkError::Interface); }
    if build.implementation.is_empty() || build.implementation.len() > MAX_MODEL_HOST_BYTES
        || std::str::from_utf8(build.implementation).is_err()
        || build.implementation.iter().all(u8::is_ascii_whitespace)
        || build.implementation.contains(&0)
        || pack.implementation != ArtifactDigest::of(build.implementation) {
        return Err(LinkError::Implementation);
    }
    if build.weights.len() > MAX_MODEL_WEIGHTS_BYTES { return Err(LinkError::Weights); }
    check_product_inputs(&pack.product, &pack.version, &pack.target, build.target,
        Some(pack.weights), Some((build.storage, build.weights)))?;
    let (kind, budget, domain) = match build.role {
        ContextRole::Memory => (StrandKind::MemoryContextReview, HostBudgetKind::MemoryContextReviewV1,
            &b"harwness.signal-graph/memory-context"[..]),
        ContextRole::Dream => (StrandKind::DreamContextReview, HostBudgetKind::DreamContextReviewV1,
            &b"harwness.signal-graph/dream-context"[..]),
    };
    let installed = Installed::single_abi(kind, domain, &interface, pack.digest()?, Processing::Unspecified);
    let signal_profile = BoundProfile::from_product(build.owner, &[ProductStrand {
        installed, requirement: contract.review, budget_owner: budget,
    }]).map_err(|_| LinkError::Contract)?;
    Ok(CheckedMemoryContext { role: build.role, owner: build.owner, release: build.release,
        layout, pack, weights: build.weights, signal_profile })
}
