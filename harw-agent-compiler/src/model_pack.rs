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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weights: Option<Weights>,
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
    components: &'a [CompiledComponent<S, R>],
    weights: Option<(Storage, &'a [u8])>,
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
            .find(|entry| entry.abi.capability() == capability)
    }

    /// Exact data checked by the linker. Absence is for code-only products.
    /// NativeModel::start still requires nonempty verified weight bytes.
    #[must_use]
    pub fn weights(&self) -> Option<(Storage, &'a [u8])> {
        self.weights
    }
}

/// A refused product. Errors carry no private bytes or producer strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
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
        if self.digest()? != expected {
            return Err(LinkError::Manifest);
        }
        if self.product.kind != "model"
            || u64::from(self.product.major) != self.version.0.major
            || ![&self.product.namespace, &self.product.name]
                .iter()
                .all(|s| {
                    !s.is_empty()
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                })
        {
            return Err(LinkError::Product);
        }
        if target.is_empty() || self.target != target {
            return Err(LinkError::Target);
        }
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
            if entry.implementation != spec.implementation {
                return Err(LinkError::Implementation);
            }
        }
        match (self.weights, weights) {
            (None, None) => {}
            (Some(spec), Some((storage, bytes)))
                if !bytes.is_empty()
                    && spec.storage == storage
                    && spec.digest == ArtifactDigest::of(bytes) => {}
            _ => return Err(LinkError::Weights),
        }
        Ok(ModelLink {
            digest: expected,
            components: compiled,
            weights,
        })
    }
}
