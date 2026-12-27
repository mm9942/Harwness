//! Freezing a checked draft and the canonical digest of the result.
//!
//! # Encoding
//! Fields are written in a fixed order. Integers are 8 bytes, big-endian.
//! Text and lists start with their length. Every enum variant starts with a
//! one-byte tag that is never reused. The encoding begins with [`DOMAIN`] and
//! the schema version. Nothing is taken from `Display`, `Debug` or JSON output.
//! Structs are taken apart field by field, so a new field does not compile
//! until it is encoded. A changed encoding needs a new schema version.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroU16;

use harw_digest::ContentDigest;
use serde::de::value::MapAccessDeserializer;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::PyError;
use crate::ids::{AdapterId, EnvRevisionId, FileRef, HostName, OperationId, PlanDigest};
use crate::ir::{
    ArgSpec, ArgType, ConcurrencyContract, EffectKind, InputSpec, OperationContract, PlanOutput,
    PyNode, PyPlanDraft, ResourceBounds, named_fields, unique_map, unique_set,
};
use crate::validate::CheckedDraft;
use crate::value::{ArgValue, ArtifactRef, Expr, Literal, ScalarType, ValueRef, ValueType};

/// Separates plan digests from every other use of the same hash.
const DOMAIN: &str = "harw-python-core/frozen-plan";

/// Most egress targets one plan can be bound to.
pub const MAX_EGRESS_TARGETS: u32 = 64;

named_fields! {
    /// Everything the host resolved for a checked draft.
    ///
    /// This is what the caller *states*. [`freeze`] checks that it fits the draft,
    /// not that it is true; the host resolves it from trusted sources and checks
    /// it again before dispatch. Stored artifacts are not listed here: their
    /// identity stands in the draft and is a claim, see [`ArtifactRef`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
    pub struct ResolvedBindings {
        /// The environment.
        pub env: ResolvedEnv,
        /// Digest of the worker that will interpret the plan.
        pub worker: ContentDigest,
        /// The implementation of every used operation.
        #[serde(deserialize_with = "unique_map")]
        pub adapters: BTreeMap<OperationId, AdapterIdentity>,
        /// The content of every requested file.
        #[serde(deserialize_with = "unique_map")]
        pub files: BTreeMap<FileRef, ResolvedFile>,
        /// The state of every output path as the host saw it before approval.
        /// Required: a host that does not know must not look like
        /// [`TargetState::Absent`].
        #[serde(deserialize_with = "unique_map")]
        pub outputs: BTreeMap<FileRef, TargetState>,
        /// The network scope.
        pub network: NetworkScope,
    }
}

named_fields! {
    /// An exact environment.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
    pub struct ResolvedEnv {
        /// Must equal the revision the draft requests.
        pub revision: EnvRevisionId,
        /// Digest of the full manifest: interpreter, ABI, platform and packages.
        pub manifest: ContentDigest,
    }
}

named_fields! {
    /// An exact implementation of an operation.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
    pub struct AdapterIdentity {
        /// Which adapter.
        pub id: AdapterId,
        /// Digest of its code.
        pub digest: ContentDigest,
    }
}

named_fields! {
    /// The exact content of a requested file.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
    pub struct ResolvedFile {
        /// Digest of the content.
        pub digest: ContentDigest,
        /// Size of the content.
        pub size_bytes: u64,
    }
}

/// What the host saw under an output path before approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetState {
    /// Nothing is there.
    Absent,
    /// A file with this content is there.
    Existing(ResolvedFile),
}

/// One spelling per value: the derived decoder would also take
/// `{"absent": null}`.
impl<'de> Deserialize<'de> for TargetState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Object {
            Existing(ResolvedFile),
        }

        struct State;

        impl<'de> Visitor<'de> for State {
            type Value = TargetState;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("`absent` or an object with `existing`")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value == "absent" {
                    Ok(TargetState::Absent)
                } else {
                    Err(E::unknown_variant(value, &["absent", "existing"]))
                }
            }

            fn visit_map<A: MapAccess<'de>>(self, access: A) -> Result<Self::Value, A::Error> {
                let Object::Existing(file) =
                    Object::deserialize(MapAccessDeserializer::new(access))?;
                Ok(TargetState::Existing(file))
            }
        }

        deserializer.deserialize_any(State)
    }
}

/// Which network access the plan is bound to. Describes a scope; grants none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkScope {
    /// No network.
    Denied,
    /// Only these targets.
    Egress(BTreeSet<EgressTarget>),
}

/// One spelling per value: the derived decoder would also take
/// `{"denied": null}`.
impl<'de> Deserialize<'de> for NetworkScope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Object {
            Egress(#[serde(deserialize_with = "unique_set")] BTreeSet<EgressTarget>),
        }

        struct Scope;

        impl<'de> Visitor<'de> for Scope {
            type Value = NetworkScope;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("`denied` or an object with `egress`")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value == "denied" {
                    Ok(NetworkScope::Denied)
                } else {
                    Err(E::unknown_variant(value, &["denied", "egress"]))
                }
            }

            fn visit_map<A: MapAccess<'de>>(self, access: A) -> Result<Self::Value, A::Error> {
                let Object::Egress(targets) =
                    Object::deserialize(MapAccessDeserializer::new(access))?;
                Ok(NetworkScope::Egress(targets))
            }
        }

        deserializer.deserialize_any(Scope)
    }
}

named_fields! {
    /// One reachable service.
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
    pub struct EgressTarget {
        /// Host name.
        pub host: HostName,
        /// Port.
        pub port: NonZeroU16,
    }
}

/// A checked draft bound to exact identities, with its digest.
///
/// It cannot be changed and carries no authority: a digest identifies what a
/// person may review, it does not say that anyone did. Only [`freeze`] creates
/// one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrozenPlan {
    checked: CheckedDraft,
    bindings: ResolvedBindings,
    digest: PlanDigest,
}

impl FrozenPlan {
    /// The checked draft.
    #[must_use]
    pub const fn checked(&self) -> &CheckedDraft {
        &self.checked
    }

    /// The bound identities.
    #[must_use]
    pub const fn bindings(&self) -> &ResolvedBindings {
        &self.bindings
    }

    /// The identity of this plan.
    #[must_use]
    pub const fn digest(&self) -> PlanDigest {
        self.digest
    }

    /// Compares this plan with a digest from a store, a review or a client.
    ///
    /// # Errors
    /// [`PyError::DigestMismatch`] if they differ.
    pub fn ensure_digest(&self, expected: &PlanDigest) -> Result<(), PyError> {
        if self.digest == *expected {
            Ok(())
        } else {
            Err(PyError::DigestMismatch)
        }
    }
}

/// Binds a checked draft to resolved identities and computes the digest.
///
/// The bindings must fit exactly: the requested environment, one adapter per
/// used operation, content for every requested file, the state of every output
/// path, and nothing else. An output whose target exists needs
/// [`PlanOutput::replace_existing`]; an absent target is accepted either way.
///
/// The bound target state is a claim about an earlier moment. The host has to
/// check the state again directly before it publishes the file, and must not
/// publish if it differs.
///
/// Egress needs at least one target and an operation that declares network use.
/// Denied network is always accepted, because it only takes away.
///
/// # Errors
/// A [`PyError`] naming the first binding that does not fit.
pub fn freeze(checked: CheckedDraft, bindings: ResolvedBindings) -> Result<FrozenPlan, PyError> {
    let draft = checked.draft();
    if bindings.env.revision != draft.requested_env {
        return Err(PyError::EnvironmentMismatch {
            requested: draft.requested_env.clone(),
            resolved: bindings.env.revision,
        });
    }
    let used = checked.contracts();
    if let Some(operation) = used.keys().find(|id| !bindings.adapters.contains_key(*id)) {
        return Err(PyError::MissingAdapter {
            operation: operation.clone(),
        });
    }
    if let Some(operation) = bindings.adapters.keys().find(|id| !used.contains_key(*id)) {
        return Err(PyError::UnexpectedAdapter {
            operation: operation.clone(),
        });
    }
    let files = checked.requested_files();
    if let Some(file) = files
        .iter()
        .find(|file| !bindings.files.contains_key(*file))
    {
        return Err(PyError::MissingFile { file: file.clone() });
    }
    if let Some(file) = bindings.files.keys().find(|file| !files.contains(*file)) {
        return Err(PyError::UnexpectedFile { file: file.clone() });
    }
    if let Some(output) = draft
        .outputs
        .iter()
        .find(|output| !bindings.outputs.contains_key(&output.target))
    {
        return Err(PyError::MissingTargetState {
            target: output.target.clone(),
        });
    }
    if let Some(target) = bindings
        .outputs
        .keys()
        .find(|target| !draft.outputs.iter().any(|o| o.target == **target))
    {
        return Err(PyError::UnexpectedTargetState {
            target: target.clone(),
        });
    }
    if let Some(output) = draft.outputs.iter().find(|output| {
        !output.replace_existing
            && matches!(
                bindings.outputs.get(&output.target),
                Some(TargetState::Existing(_))
            )
    }) {
        return Err(PyError::ReplaceNotRequested {
            target: output.target.clone(),
        });
    }
    if let NetworkScope::Egress(targets) = &bindings.network {
        if targets.is_empty() {
            return Err(PyError::EmptyEgress);
        }
        if u32::try_from(targets.len()).map_or(true, |count| count > MAX_EGRESS_TARGETS) {
            return Err(PyError::LimitExceeded {
                what: "egress targets",
                limit: MAX_EGRESS_TARGETS.into(),
            });
        }
        if !used
            .values()
            .any(|contract| contract.effects().contains(EffectKind::Network))
        {
            return Err(PyError::UndeclaredNetwork);
        }
    }
    let digest = plan_digest(&checked, &bindings);
    Ok(FrozenPlan {
        checked,
        bindings,
        digest,
    })
}

fn plan_digest(checked: &CheckedDraft, bindings: &ResolvedBindings) -> PlanDigest {
    let mut out = Encoder(Vec::new());
    out.text(DOMAIN);
    out.draft(checked.draft());
    out.list(checked.contracts().values(), Encoder::contract);
    out.bindings(bindings);
    PlanDigest(ContentDigest::of(&out.0))
}

struct Encoder(Vec<u8>);

impl Encoder {
    fn tag(&mut self, tag: u8) {
        self.0.push(tag);
    }

    fn number(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }

    /// Lossless on every supported platform: `usize` has at most 64 bits.
    fn length(&mut self, value: usize) {
        self.number(value as u64);
    }

    fn text(&mut self, value: &str) {
        self.length(value.len());
        self.0.extend_from_slice(value.as_bytes());
    }

    fn flag(&mut self, value: bool) {
        self.tag(u8::from(value));
    }

    fn digest(&mut self, value: &ContentDigest) {
        self.0.extend_from_slice(value.as_bytes());
    }

    fn list<T>(
        &mut self,
        items: impl ExactSizeIterator<Item = T>,
        mut write: impl FnMut(&mut Self, T),
    ) {
        self.length(items.len());
        for item in items {
            write(self, item);
        }
    }

    fn operation(&mut self, id: &OperationId) {
        let OperationId { name, version } = id;
        self.text(name.as_str());
        self.number(version.get().into());
    }

    fn draft(&mut self, draft: &PyPlanDraft) {
        let PyPlanDraft {
            schema_version,
            requested_env,
            nodes,
            outputs,
            requested_bounds,
        } = draft;
        self.number(schema_version.number().into());
        self.text(requested_env.as_str());
        // The list order of steps and outputs has no meaning. Step ids and
        // output paths are unique in a checked draft.
        let mut nodes: Vec<_> = nodes.iter().collect();
        nodes.sort_by(|a, b| a.id.cmp(&b.id));
        self.list(nodes.into_iter(), Self::node);
        let mut outputs: Vec<_> = outputs.iter().collect();
        outputs.sort_by(|a, b| a.target.cmp(&b.target));
        self.list(outputs.into_iter(), |out, output| {
            let PlanOutput {
                step,
                target,
                replace_existing,
            } = output;
            out.text(step.as_str());
            out.text(target.as_str());
            out.flag(*replace_existing);
        });
        self.resources(requested_bounds);
    }

    fn node(&mut self, node: &PyNode) {
        let PyNode {
            id,
            operation,
            inputs,
            args,
            depends_on,
        } = node;
        self.text(id.as_str());
        self.operation(operation);
        self.list(inputs.iter(), |out, (name, value)| {
            out.text(name.as_str());
            out.value_ref(value);
        });
        self.list(args.iter(), |out, (name, value)| {
            out.text(name.as_str());
            out.arg(value);
        });
        self.list(depends_on.iter(), |out, step| out.text(step.as_str()));
    }

    fn resources(&mut self, bounds: &ResourceBounds) {
        let ResourceBounds {
            wall_time_ms,
            cpu_time_ms,
            memory_bytes,
            output_bytes,
            max_processes,
            max_parallel_steps,
        } = *bounds;
        self.number(wall_time_ms.get());
        self.number(cpu_time_ms.get());
        self.number(memory_bytes.get());
        self.number(output_bytes.get());
        self.number(max_processes.get().into());
        self.number(max_parallel_steps.get().into());
    }

    fn value_ref(&mut self, value: &ValueRef) {
        match value {
            ValueRef::Literal(literal) => {
                self.tag(1);
                self.literal(literal);
            }
            ValueRef::File(file) => {
                self.tag(2);
                self.text(file.as_str());
            }
            ValueRef::Artifact(artifact) => {
                self.tag(3);
                let ArtifactRef {
                    id,
                    version,
                    digest,
                    media_type,
                    size_bytes,
                } = artifact;
                self.text(id.as_str());
                self.number(version.get().into());
                self.digest(digest);
                self.text(media_type.as_str());
                self.number(*size_bytes);
            }
            ValueRef::Step(step) => {
                self.tag(4);
                self.text(step.as_str());
            }
            ValueRef::Live(object) => {
                self.tag(5);
                self.text(object.as_str());
            }
        }
    }

    fn literal(&mut self, literal: &Literal) {
        match literal {
            Literal::Bool(value) => {
                self.tag(1);
                self.flag(*value);
            }
            Literal::Int(value) => {
                self.tag(2);
                self.0.extend_from_slice(&value.to_be_bytes());
            }
            Literal::Float(value) => {
                self.tag(3);
                self.number(value.get().to_bits());
            }
            Literal::Text(value) => {
                self.tag(4);
                self.text(value);
            }
        }
    }

    fn arg(&mut self, value: &ArgValue) {
        match value {
            ArgValue::Literal(literal) => {
                self.tag(1);
                self.literal(literal);
            }
            ArgValue::Column(column) => {
                self.tag(2);
                self.text(column.as_str());
            }
            ArgValue::Columns(columns) => {
                self.tag(3);
                self.list(columns.iter(), |out, column| out.text(column.as_str()));
            }
            ArgValue::Expr(expr) => {
                self.tag(4);
                self.expr(expr);
            }
        }
    }

    /// Recursion is bounded: validation limits the depth.
    fn expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Column(column) => {
                self.tag(1);
                self.text(column.as_str());
            }
            Expr::Literal(literal) => {
                self.tag(2);
                self.literal(literal);
            }
            Expr::Eq { left, right } => {
                self.tag(3);
                self.expr(left);
                self.expr(right);
            }
            Expr::And(parts) => {
                self.tag(4);
                self.list(parts.iter(), Self::expr);
            }
            Expr::Or(parts) => {
                self.tag(5);
                self.list(parts.iter(), Self::expr);
            }
            Expr::IsNull(column) => {
                self.tag(6);
                self.text(column.as_str());
            }
        }
    }

    fn contract(&mut self, contract: &OperationContract) {
        let OperationContract {
            id,
            inputs,
            args,
            output,
            effects,
            concurrency,
        } = contract;
        self.operation(id);
        self.list(inputs.values(), |out, spec| {
            let InputSpec {
                name,
                accepts,
                required,
            } = spec;
            out.text(name.as_str());
            out.list(accepts.iter(), |out, ty| out.value_type(*ty));
            out.flag(*required);
        });
        self.list(args.values(), |out, spec| {
            let ArgSpec { name, ty, required } = spec;
            out.text(name.as_str());
            match ty {
                ArgType::Scalar(scalar) => {
                    out.tag(1);
                    out.scalar_type(*scalar);
                }
                ArgType::Column => out.tag(2),
                ArgType::Columns => out.tag(3),
                ArgType::Predicate => out.tag(4),
            }
            out.flag(*required);
        });
        self.value_type(*output);
        let effects: Vec<_> = effects.iter().collect();
        self.list(effects.into_iter(), |out, effect| {
            out.tag(match effect {
                EffectKind::ReadFile => 1,
                EffectKind::ReadArtifact => 2,
                EffectKind::WriteArtifact => 3,
                EffectKind::Network => 4,
            });
        });
        self.tag(match concurrency {
            ConcurrencyContract::Serial => 1,
            ConcurrencyContract::IndependentInputs => 2,
        });
    }

    fn value_type(&mut self, ty: ValueType) {
        match ty {
            ValueType::Scalar(scalar) => {
                self.tag(1);
                self.scalar_type(scalar);
            }
            ValueType::File => self.tag(2),
            ValueType::Artifact => self.tag(3),
            ValueType::Dataset => self.tag(4),
        }
    }

    fn scalar_type(&mut self, ty: ScalarType) {
        self.tag(match ty {
            ScalarType::Bool => 1,
            ScalarType::Int => 2,
            ScalarType::Float => 3,
            ScalarType::Text => 4,
        });
    }

    fn bindings(&mut self, bindings: &ResolvedBindings) {
        let ResolvedBindings {
            env: ResolvedEnv { revision, manifest },
            worker,
            adapters,
            files,
            outputs,
            network,
        } = bindings;
        self.text(revision.as_str());
        self.digest(manifest);
        self.digest(worker);
        self.list(
            adapters.iter(),
            |out, (operation, AdapterIdentity { id, digest })| {
                out.operation(operation);
                out.text(id.as_str());
                out.digest(digest);
            },
        );
        self.list(
            files.iter(),
            |out, (file, ResolvedFile { digest, size_bytes })| {
                out.text(file.as_str());
                out.digest(digest);
                out.number(*size_bytes);
            },
        );
        self.list(outputs.iter(), |out, (target, state)| {
            out.text(target.as_str());
            match state {
                TargetState::Absent => out.tag(1),
                TargetState::Existing(ResolvedFile { digest, size_bytes }) => {
                    out.tag(2);
                    out.digest(digest);
                    out.number(*size_bytes);
                }
            }
        });
        match network {
            NetworkScope::Denied => self.tag(1),
            NetworkScope::Egress(targets) => {
                self.tag(2);
                self.list(targets.iter(), |out, EgressTarget { host, port }| {
                    out.text(host.as_str());
                    out.number(port.get().into());
                });
            }
        }
    }
}
