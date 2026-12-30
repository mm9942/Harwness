//! Shared preflight for the explicitly selected embedded WorkState product.
//! These limits apply to this build path only. They are chosen from the
//! compiler's artifact bounds, not imposed on arbitrary model contracts.
use super::{ArtifactDigest, LinkError, ModelIr, ModelPack, WORK_INTERFACE_V1};
use super::signal_graph::{
    BoundProfile, CheckedGraph, GraphError, HostBudgetKind, Installed,
    Processing, ProductStrand, SignalGraph, StrandKind,
};

/// Maximum bytes read from model-ir.json in this embedded build.
pub const MAX_MODEL_IR_BYTES: usize = harw_agent_artifact::MAX_HEADER_LEN;
/// Maximum bytes read from model-pack.json in this embedded build.
pub const MAX_MODEL_PACK_BYTES: usize = harw_agent_artifact::MAX_HEADER_LEN;
/// Maximum bytes read from host.rs in this embedded build.
pub const MAX_MODEL_HOST_BYTES: usize = harw_agent_artifact::MAX_PAYLOAD_LEN;
/// Maximum bytes read from weights.bin in this embedded build.
pub const MAX_MODEL_WEIGHTS_BYTES: usize = harw_agent_artifact::MAX_PAYLOAD_LEN;

/// Immutable preflight result. Keep the validated source slices together with
/// their parsed contract to avoid reopening paths or reparsing other bytes.
/// It does not assert that a Rust symbol exists, a provider is live, or a
/// user has granted permission to execute a turn.
pub struct HostedProduct<'a> {
    release: ArtifactDigest,
    ir: ModelIr,
    pack: ModelPack,
    ir_bytes: &'a [u8],
    pack_bytes: &'a [u8],
    host: &'a [u8],
    weights: &'a [u8],
}

impl<'a> HostedProduct<'a> {
    /// Independently selected release matched by this contract.
    #[must_use]
    pub fn release(&self) -> ArtifactDigest {
        self.release
    }

    /// Consumer artifact verified against the supplied owner.
    #[must_use]
    pub fn owner(&self) -> ArtifactDigest {
        self.ir.owner
    }

    /// Product target verified against the selected build target.
    #[must_use]
    pub fn target(&self) -> &str {
        &self.pack.target
    }

    /// Checked consumer requirements, including optional and forbidden edges.
    #[must_use]
    pub fn ir(&self) -> &ModelIr {
        &self.ir
    }

    /// Checked provider manifest.
    #[must_use]
    pub fn pack(&self) -> &ModelPack {
        &self.pack
    }

    /// Original contract bytes. The release digest binds the typed value.
    #[must_use]
    pub fn ir_bytes(&self) -> &'a [u8] {
        self.ir_bytes
    }

    /// Original manifest bytes. The manifest digest binds the typed value.
    #[must_use]
    pub fn pack_bytes(&self) -> &'a [u8] {
        self.pack_bytes
    }

    /// Reuse the shared default builder with the already checked hosted
    /// WorkState manifest. The exact combined V1 interface is unchanged.
    fn signal_profile(&self) -> Result<BoundProfile, GraphError> {
        let installed = Installed::single_abi(
            StrandKind::WorkState, b"harwness.signal-graph/work-state", WORK_INTERFACE_V1,
            self.pack.digest().map_err(|_| GraphError::Binding)?, Processing::Hybrid,
        );
        BoundProfile::from_product(self.owner(), &[ProductStrand {
            installed, requirement: self.ir.work_advice, budget_owner: HostBudgetKind::HostedWorkV1,
        }])
    }

    /// Build-selected standard graph. No per-user or per-turn declaration.
    pub fn default_signal_graph(&self) -> Result<SignalGraph, GraphError> {
        Ok(self.signal_profile()?.graph().clone())
    }

    pub fn default_signal_graph_bytes(&self) -> Result<Vec<u8>, GraphError> {
        Ok(self.signal_profile()?.bytes().to_vec())
    }

    /// Reconstructs from the actual checked release, rejects any substituted
    /// profile even if repinned, and returns a passive topology token.
    pub fn check_default_signal_graph(&self, pin: ArtifactDigest, bytes: &[u8])
        -> Result<CheckedGraph, GraphError> {
        let profile = self.signal_profile()?;
        profile.verify(pin, bytes)?;
        Ok(profile.checked().clone())
    }

    /// Exact implementation bytes bound by the reviewed descriptor.
    #[must_use]
    pub fn host(&self) -> &'a [u8] {
        self.host
    }

    /// Exact embedded payload bound by the reviewed descriptor.
    #[must_use]
    pub fn weights(&self) -> &'a [u8] {
        self.weights
    }
}

/// Assemble one demanded hosted WorkAdvice product without I/O or activation.
/// The caller supplies the reviewed release, actual consuming artifact digest
/// and build target independently of the files. A caller reading from storage
/// must enforce the same limits while reading, before allocating each buffer.
///
/// JSON field order and whitespace are immaterial to the existing digest
/// contract. Decode directly from the slices so duplicate keys are rejected.
/// Serde also accepts positional arrays for some structs, so separately check
/// object shape, including component and weight records with named fields.
///
/// # Errors
/// Refuses malformed or oversized inputs, missing payloads, and any violation
/// of [`ModelIr::check_hosted_product`]. An unselected optional product is
/// omitted at the caller. Selecting this particular hosted path requires its
/// implementation and weights even for optional edges.
pub fn assemble_hosted_product<'a>(
    release: ArtifactDigest,
    owner: ArtifactDigest,
    target: &str,
    ir: &'a [u8],
    pack: &'a [u8],
    host: &'a [u8],
    weights: &'a [u8],
) -> Result<HostedProduct<'a>, LinkError> {
    if ir.is_empty() || ir.len() > MAX_MODEL_IR_BYTES {
        return Err(LinkError::Contract);
    }
    if pack.is_empty() || pack.len() > MAX_MODEL_PACK_BYTES {
        return Err(LinkError::Manifest);
    }
    if host.is_empty() || host.len() > MAX_MODEL_HOST_BYTES {
        return Err(LinkError::Implementation);
    }
    if weights.is_empty() || weights.len() > MAX_MODEL_WEIGHTS_BYTES {
        return Err(LinkError::Weights);
    }
    if target.is_empty() || target.len() > MAX_MODEL_PACK_BYTES {
        return Err(LinkError::Target);
    }
    if std::str::from_utf8(host).is_err()
        || host.iter().all(u8::is_ascii_whitespace)
        || host.contains(&0)
    {
        return Err(LinkError::Implementation);
    }
    let contract: ModelIr = serde_json::from_slice(ir).map_err(|_| LinkError::Contract)?;
    if !ir.trim_ascii_start().starts_with(b"{") {
        return Err(LinkError::Contract);
    }
    let manifest: ModelPack = serde_json::from_slice(pack).map_err(|_| LinkError::Manifest)?;
    let shape: serde_json::Value = serde_json::from_slice(pack).map_err(|_| LinkError::Manifest)?;
    if !shape.is_object()
        || shape.get("components").and_then(serde_json::Value::as_array)
            .is_none_or(|entries| !entries.iter().all(serde_json::Value::is_object))
        || shape.get("weights").is_some_and(|record| !record.is_object())
    {
        return Err(LinkError::Manifest);
    }
    contract.check_hosted_product(release, owner, &manifest, target, host, weights)?;
    Ok(HostedProduct {
        release,
        ir: contract,
        pack: manifest,
        ir_bytes: ir,
        pack_bytes: pack,
        host,
        weights,
    })
}
