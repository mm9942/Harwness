//! A single structured observation component. This wire family cannot be
//! decoded as a V1 WorkState, RecallMetadata or SessionContext component.
//! A release pin identifies the consumer, the layout and the provider together.
//! No activation, identity discovery or data access occurs during compilation.

use super::{
    ArtifactDigest, DefinitionId, LinkError, MAX_MODEL_HOST_BYTES, MAX_MODEL_IR_BYTES,
    MAX_MODEL_PACK_BYTES, MAX_MODEL_WEIGHTS_BYTES, Requirement, Storage, Version, Weights,
    canonical_json, check_product_inputs, relations::{CheckedLayout, RelationLayout},
};
use serde::{Deserialize, Serialize};
use super::signal_graph::{BoundProfile, HostBudgetKind, Installed, Processing, ProductStrand, StrandKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelationSchema {
    #[serde(rename = "harwness.relation-ir/v1")]
    V1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelationAbi {
    #[serde(rename = "harwness.direct-context/v1")]
    DirectContextV1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelationIr {
    pub schema: RelationSchema,
    pub owner: ArtifactDigest,
    pub layout: ArtifactDigest,
    pub pack: ArtifactDigest,
    pub review: Requirement,
}

/// One component only. The ABI also versions the manifest. There is no
/// shared signature or fallback constructor with the legacy pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelationPack {
    pub abi: RelationAbi,
    pub product: DefinitionId,
    pub version: Version,
    pub target: String,
    pub interface: ArtifactDigest,
    pub implementation: ArtifactDigest,
    pub weights: Weights,
}

/// Build the interface preimage for release tooling. Each reference holds
/// two scoped endpoint identities and their revisions. Fields are in layout
/// order. Host grants and the ledger epoch are never part of the engine input.
#[must_use]
pub fn relation_interface(layout: ArtifactDigest) -> Vec<u8> {
    let mut bytes = b"harwness.direct-context/v1:RelationRow->ContextAdvice;factory/v1:VerifiedPackage->RelationEngine\0".to_vec();
    bytes.extend_from_slice(layout.as_bytes());
    bytes
}

impl RelationIr {
    pub fn digest(&self) -> Result<ArtifactDigest, LinkError> {
        let value = serde_json::to_value(self).map_err(|_| LinkError::Contract)?;
        Ok(ArtifactDigest::of(&canonical_json(&value)))
    }
}

impl RelationPack {
    pub fn digest(&self) -> Result<ArtifactDigest, LinkError> {
        let value = serde_json::to_value(self).map_err(|_| LinkError::Manifest)?;
        Ok(ArtifactDigest::of(&canonical_json(&value)))
    }
}

/// Non-wire proof of checked immutable inputs. It cannot grant a read.
pub struct CheckedRelations<'a> {
    release: ArtifactDigest,
    owner: ArtifactDigest,
    layout: CheckedLayout,
    pack: RelationPack,
    weights: &'a [u8],
    signal_profile: BoundProfile,
}

impl<'a> CheckedRelations<'a> {
    pub fn layout(&self) -> &CheckedLayout { &self.layout }
    pub fn owner(&self) -> ArtifactDigest { self.owner }
    pub fn release(&self) -> ArtifactDigest { self.release }
    pub fn pack(&self) -> &RelationPack { &self.pack }
    pub fn weights(&self) -> &'a [u8] { self.weights }
    /// Checked product declaration only; not a linked factory or grant.
    pub fn signal_profile(&self) -> &BoundProfile { &self.signal_profile }
}

/// Inputs from an independently trusted host build, never from the wire
/// manifest. The source bytes are those of the selected implementation.
pub struct RelationBuild<'a> {
    pub owner: ArtifactDigest,
    pub release: ArtifactDigest,
    pub reviewed_layout: ArtifactDigest,
    pub target: &'a str,
    pub implementation: &'a [u8],
    pub storage: Storage,
    pub weights: &'a [u8],
}

fn decode<T: serde::de::DeserializeOwned + Serialize>(bytes: &[u8]) -> Option<T> {
    let typed = serde_json::from_slice::<T>(bytes).ok()?;
    let shape = serde_json::from_slice::<serde_json::Value>(bytes).ok()?;
    (shape.is_object() && shape == serde_json::to_value(&typed).ok()?).then_some(typed)
}

/// Assemble a selected edge. Omit an undemanded optional component at the
/// caller. A selected component requires all its reviewed inputs.
///
/// # Errors
/// Invalid declarations, absent provider bytes or any mismatched pin.
pub fn assemble_relations<'a>(
    build: RelationBuild<'a>, ir: &[u8], manifest: &[u8], declaration: &[u8],
) -> Result<CheckedRelations<'a>, LinkError> {
    if ir.len() > MAX_MODEL_IR_BYTES || declaration.len() > MAX_MODEL_IR_BYTES {
        return Err(LinkError::Contract);
    }
    if manifest.len() > MAX_MODEL_PACK_BYTES {
        return Err(LinkError::Manifest);
    }
    let contract: RelationIr = decode(ir).ok_or(LinkError::Contract)?;
    if contract.digest()? != build.release || contract.owner != build.owner
        || build.owner.as_bytes() == &[0; 32] || contract.review == Requirement::Forbidden
    {
        return Err(LinkError::Contract);
    }
    let layout = RelationLayout::decode(declaration)?.compile(build.reviewed_layout)?;
    if contract.layout != layout.digest() {
        return Err(LinkError::Interface);
    }
    let pack: RelationPack = decode(manifest).ok_or(LinkError::Manifest)?;
    if contract.pack != pack.digest()? {
        return Err(LinkError::Manifest);
    }
    if pack.interface != ArtifactDigest::of(&relation_interface(layout.digest())) {
        return Err(LinkError::Interface);
    }
    if build.implementation.is_empty() || build.implementation.len() > MAX_MODEL_HOST_BYTES
        || std::str::from_utf8(build.implementation).is_err()
        || build.implementation.iter().all(u8::is_ascii_whitespace)
        || build.implementation.contains(&0)
        || pack.implementation != ArtifactDigest::of(build.implementation)
    {
        return Err(LinkError::Implementation);
    }
    if build.weights.len() > MAX_MODEL_WEIGHTS_BYTES {
        return Err(LinkError::Weights);
    }
    check_product_inputs(
        &pack.product, &pack.version, &pack.target, build.target,
        Some(pack.weights), Some((build.storage, build.weights)),
    )?;
    // The full checked layout is part of the combined relation ABI. It
    // remains distinct from the original SessionContextV1 review interface.
    let installed = Installed::single_abi(
        StrandKind::Relevance, b"harwness.signal-graph/direct-context",
        &relation_interface(layout.digest()), pack.digest()?, Processing::Unspecified,
    );
    let signal_profile = BoundProfile::from_product(build.owner, &[ProductStrand {
        installed, requirement: contract.review, budget_owner: HostBudgetKind::DirectContextReviewV1,
    }]).map_err(|_| LinkError::Contract)?;
    Ok(CheckedRelations {
        release: build.release, owner: build.owner, layout, pack, weights: build.weights, signal_profile,
    })
}
