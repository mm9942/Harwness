//! First-party operations, their descriptors and the catalog.
//!
//! Each declaration generates a typed node constructor and an [`OperationDescriptor`].
//! The model schema comes from the same contract. A worker finds its adapter
//! by [`OperationId`]. Nothing here runs an operation.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use crate::PyError;
use crate::ids::{ColumnName, OperationId, StepId};
use crate::ir::{
    ArgType, ConcurrencyContract, EffectKind, OperationCatalog, OperationContract, PyNode,
};
use crate::validate::CheckedDraft;
use crate::value::{Expr, MAX_FLOAT_TEXT, ScalarType, ValueRef, ValueType};

/// A contract plus what only discovery needs.
#[derive(Debug, Clone, PartialEq)]
pub struct OperationDescriptor {
    contract: OperationContract,
    summary: &'static str,
}

impl OperationDescriptor {
    /// Describes an operation in one line.
    #[must_use]
    pub const fn new(contract: OperationContract, summary: &'static str) -> Self {
        Self { contract, summary }
    }

    /// What the validator sees. Its id is also the dispatch key.
    #[must_use]
    pub const fn contract(&self) -> &OperationContract {
        &self.contract
    }

    /// One line for discovery. Not part of the plan digest.
    #[must_use]
    pub const fn summary(&self) -> &'static str {
        self.summary
    }

    /// Strict JSON schema of one plan step with this operation. References
    /// point to [`schema_definitions`], which the caller places under `$defs`
    /// of the document root.
    ///
    /// The schema helps a model to write a step. The decoder and the validator
    /// decide; they also check names, lengths, nesting and the range of floats.
    #[must_use]
    pub fn step_schema(&self) -> Value {
        step_schema(&self.contract)
    }
}

/// Implemented by each generated operation marker.
pub trait ReviewOperation: 'static {
    /// Resolve the marker's generated contract.
    ///
    /// # Errors
    /// Returns an error for an invalid declaration.
    fn review_descriptor(&self) -> Result<OperationDescriptor, PyError>;
}

/// Host-side identity resolution for a *specific* operation. This is not an
/// execution capability. An export implementation cannot stand in for a loader.
///
/// ```compile_fail,E0277
/// use harw_python_core::{AdapterIdentity, ExportCsv, LoadCsv, ReviewAdapterFor};
/// struct Exporter(AdapterIdentity);
/// impl ReviewAdapterFor<ExportCsv> for Exporter {
///     fn identity(&self, _: ExportCsv) -> AdapterIdentity { self.0.clone() }
/// }
/// fn wrong(owner: &Exporter) {
///     let _ = LoadCsv::register_adapter(owner);
/// }
/// ```
///
/// A partial provider also cannot be linked as a complete installation.
///
/// ```compile_fail,E0277
/// use harw_python_core::{first_party_registrations, LoadCsv, ReviewAdapterFor};
/// fn partial(owner: &impl ReviewAdapterFor<LoadCsv>) {
///     let _ = first_party_registrations(owner);
/// }
/// ```
pub trait ReviewAdapterFor<Operation: ReviewOperation> {
    /// Identify the installed adapter code for this operation.
    fn identity(&self, operation: Operation) -> crate::AdapterIdentity;
}

/// A registration can be obtained only through a typed host provider. Drafts
/// cannot supply a descriptor and an unrelated identity as independent fields.
#[derive(Debug, Clone, PartialEq)]
pub struct AdapterRegistration {
    marker: std::any::TypeId,
    descriptor: OperationDescriptor,
    identity: crate::AdapterIdentity,
}

impl AdapterRegistration {
    /// Bind a provider to its declared operation before erasing its type.
    ///
    /// # Errors
    /// Returns an error for an invalid declaration.
    pub fn bind<Operation: ReviewOperation>(
        operation: Operation,
        owner: &impl ReviewAdapterFor<Operation>,
    ) -> Result<Self, PyError> {
        Ok(Self {
            marker: std::any::TypeId::of::<Operation>(),
            descriptor: operation.review_descriptor()?,
            identity: owner.identity(operation),
        })
    }

    /// Match the actual Rust marker before comparing its wire contract.
    /// A third-party declaration can duplicate a wire ID and schema.
    /// The type ID stays process-local and never enters persistent identities.
    #[must_use]
    pub fn is_first_party(&self) -> bool {
        first_party_descriptors_declares(self.marker)
    }

    /// Consume this typed registration for canonical catalog validation.
    #[must_use]
    pub fn into_parts(self) -> (OperationDescriptor, crate::AdapterIdentity) {
        (self.descriptor, self.identity)
    }
}

/// Descriptors by operation version.
#[derive(Debug, Clone, PartialEq)]
pub struct Catalog(BTreeMap<OperationId, OperationDescriptor>);

impl Catalog {
    /// Collects descriptors, also from several sources.
    ///
    /// # Errors
    /// [`PyError::DuplicateOperation`] if one operation version appears twice.
    pub fn assemble(
        descriptors: impl IntoIterator<Item = OperationDescriptor>,
    ) -> Result<Self, PyError> {
        let mut map = BTreeMap::new();
        for descriptor in descriptors {
            let id = descriptor.contract.id().clone();
            if map.contains_key(&id) {
                return Err(PyError::DuplicateOperation { operation: id });
            }
            map.insert(id, descriptor);
        }
        Ok(Self(map))
    }

    /// The operations of this crate.
    ///
    /// # Errors
    /// Only if a declaration in this crate is wrong.
    pub fn first_party() -> Result<Self, PyError> {
        Self::assemble(first_party_descriptors()?)
    }

    /// One descriptor.
    #[must_use]
    pub fn get(&self, id: &OperationId) -> Option<&OperationDescriptor> {
        self.0.get(id)
    }

    /// All descriptors, ordered by id.
    pub fn iter(&self) -> impl Iterator<Item = &OperationDescriptor> {
        self.0.values()
    }
}

impl OperationCatalog for Catalog {
    fn contract(&self, id: &OperationId) -> Option<&OperationContract> {
        self.0.get(id).map(OperationDescriptor::contract)
    }
}

/// Whether two steps of a checked plan may run at the same time.
///
/// A declaration alone is not enough. Both operations must be declared
/// [`ConcurrencyContract::IndependentInputs`], neither may write an artifact or
/// use the network, and neither step may wait for the other. Unknown steps and
/// a step compared with itself give `false`.
///
/// The answer covers conflicts between these two steps only. A scheduler applies
/// `max_parallel_steps` itself, and nothing here is a permission to run a step.
#[must_use]
pub fn may_overlap(plan: &CheckedDraft, first: &StepId, second: &StepId) -> bool {
    let nodes: BTreeMap<&StepId, &PyNode> = plan
        .draft()
        .nodes
        .iter()
        .map(|node| (&node.id, node))
        .collect();
    let read_only = |step: &StepId| {
        nodes
            .get(step)
            .and_then(|node| plan.contracts().get(&node.operation))
            .is_some_and(|contract| {
                contract.concurrency() == ConcurrencyContract::IndependentInputs
                    && contract.effects().iter().all(|effect| match effect {
                        EffectKind::ReadFile | EffectKind::ReadArtifact => true,
                        EffectKind::WriteArtifact | EffectKind::Network => false,
                    })
            })
    };
    first != second
        && read_only(first)
        && read_only(second)
        && !waits_for(&nodes, first, second)
        && !waits_for(&nodes, second, first)
}

/// Whether `step` needs `other`, directly or through further steps.
fn waits_for(nodes: &BTreeMap<&StepId, &PyNode>, step: &StepId, other: &StepId) -> bool {
    let mut seen = BTreeSet::new();
    let mut open = vec![step];
    while let Some(node) = open.pop().and_then(|id| nodes.get(id)) {
        let data = node.inputs.values().filter_map(|value| match value {
            ValueRef::Step(id) => Some(id),
            _ => None,
        });
        for id in data.chain(&node.depends_on) {
            if id == other {
                return true;
            }
            if seen.insert(id) {
                open.push(id);
            }
        }
    }
    false
}

harw_macros::py_operation! {
    fn first_party_descriptors;
    LoadCsv {
        id: "dataset.load_csv@1",
        summary: "Reads a CSV file into a dataset.",
        inputs: { source: File },
        args: {},
        output: Dataset,
        effects: [ReadFile],
        concurrency: IndependentInputs,
    },
    Filter {
        id: "dataset.filter@1",
        summary: "Keeps the rows that satisfy a condition.",
        inputs: { data: Dataset },
        args: { predicate: Expr },
        output: Dataset,
        effects: [ReadArtifact],
        concurrency: IndependentInputs,
    },
    GroupSum {
        id: "dataset.group_sum@1",
        summary: "Groups rows by columns and sums one column per group.",
        inputs: { data: Dataset },
        args: { by: Vec<ColumnName>, column: ColumnName },
        output: Dataset,
        effects: [ReadArtifact],
        concurrency: IndependentInputs,
    },
    ExportCsv {
        id: "dataset.export_csv@1",
        summary: "Writes a dataset as a CSV artifact.",
        inputs: { data: Dataset },
        args: {},
        output: Artifact,
        effects: [ReadArtifact, WriteArtifact],
        concurrency: Serial,
    },
}

/// Shared definitions for [`OperationDescriptor::step_schema`], to be placed
/// under `$defs` of the document root.
#[must_use]
pub fn schema_definitions() -> Value {
    let text = json!({"type": "string"});
    let literal: Vec<_> = [
        ScalarType::Bool,
        ScalarType::Int,
        ScalarType::Float,
        ScalarType::Text,
    ]
    .map(scalar)
    .into();
    let operand = json!({"anyOf": [
        tagged("column", text.clone()),
        tagged("literal", json!({"anyOf": literal})),
    ]});
    let predicate = json!({"$ref": "#/$defs/predicate"});
    let several = json!({"type": "array", "minItems": 2, "items": predicate});
    let sides = [("left", operand.clone()), ("right", operand)];
    let artifact = [
        ("id", text.clone()),
        (
            "version",
            json!({"type": "integer", "minimum": 1, "maximum": u32::MAX}),
        ),
        (
            "digest",
            json!({"type": "string", "pattern": "^[0-9a-fA-F]{64}$"}),
        ),
        ("media_type", text.clone()),
        (
            "size_bytes",
            json!({"type": "integer", "minimum": 0, "maximum": u64::MAX}),
        ),
    ];
    json!({
        "predicate": {"anyOf": [
            tagged("eq", object(named(sides), &["left", "right"])),
            tagged("and", several.clone()),
            tagged("or", several),
            tagged("is_null", text),
        ]},
        "artifact_ref": object(
            named(artifact),
            &["id", "version", "digest", "media_type", "size_bytes"],
        ),
    })
}

fn named<const N: usize>(properties: [(&str, Value); N]) -> Map<String, Value> {
    properties
        .into_iter()
        .map(|(name, schema)| (name.to_owned(), schema))
        .collect()
}

fn object(properties: Map<String, Value>, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": properties,
        "required": required,
    })
}

fn tagged(tag: &str, value: Value) -> Value {
    object(named([(tag, value)]), &[tag])
}

fn scalar(ty: ScalarType) -> Value {
    match ty {
        ScalarType::Bool => tagged("bool", json!({"type": "boolean"})),
        ScalarType::Int => tagged(
            "int",
            json!({"type": "integer", "minimum": i64::MIN, "maximum": i64::MAX}),
        ),
        ScalarType::Float => tagged(
            "float",
            json!({
                "type": "string",
                "maxLength": MAX_FLOAT_TEXT,
                "pattern": r"^[+-]?([0-9]+\.?[0-9]*|\.[0-9]+)([eE][+-]?[0-9]+)?$",
                "description": "finite decimal number as text, for example 0.1",
            }),
        ),
        ScalarType::Text => tagged("text", json!({"type": "string"})),
    }
}

/// Every way to fill an input that accepts `ty`.
fn sources(ty: ValueType) -> Vec<Value> {
    let text = json!({"type": "string"});
    let step = tagged("step", text.clone());
    match ty {
        // No step produces a workspace file.
        ValueType::File => vec![tagged("file", text)],
        ValueType::Dataset => vec![step],
        ValueType::Artifact => {
            vec![
                tagged("artifact", json!({"$ref": "#/$defs/artifact_ref"})),
                step,
            ]
        }
        ValueType::Scalar(ty) => vec![tagged("literal", scalar(ty)), step],
    }
}

/// The schema of one step, derived from the contract alone.
fn step_schema(contract: &OperationContract) -> Value {
    let text = json!({"type": "string"});
    let mut inputs = Map::new();
    for spec in contract.inputs().values() {
        let mut accepted: Vec<Value> = Vec::new();
        for source in spec.accepts.iter().flat_map(|ty| sources(*ty)) {
            if !accepted.contains(&source) {
                accepted.push(source);
            }
        }
        inputs.insert(spec.name.to_string(), json!({"anyOf": accepted}));
    }
    let mut args = Map::new();
    for spec in contract.args().values() {
        let schema = match spec.ty {
            ArgType::Scalar(ty) => tagged("literal", scalar(ty)),
            ArgType::Column => tagged("column", text.clone()),
            ArgType::Columns => tagged(
                "columns",
                json!({"type": "array", "minItems": 1, "uniqueItems": true, "items": text}),
            ),
            ArgType::Predicate => tagged("expr", json!({"$ref": "#/$defs/predicate"})),
        };
        args.insert(spec.name.to_string(), schema);
    }
    let needed_inputs: Vec<_> = contract.inputs().values().filter(|s| s.required).collect();
    let needed_inputs: Vec<_> = needed_inputs.iter().map(|s| s.name.as_str()).collect();
    let needed_args: Vec<_> = contract.args().values().filter(|s| s.required).collect();
    let needed_args: Vec<_> = needed_args.iter().map(|s| s.name.as_str()).collect();
    let mut required = vec!["id", "operation"];
    if !needed_inputs.is_empty() {
        required.push("inputs");
    }
    if !needed_args.is_empty() {
        required.push("args");
    }
    let properties = [
        ("id", text.clone()),
        ("operation", json!({"const": contract.id().to_string()})),
        ("inputs", object(inputs, &needed_inputs)),
        ("args", object(args, &needed_args)),
        (
            "depends_on",
            json!({"type": "array", "uniqueItems": true, "items": text}),
        ),
    ];
    object(named(properties), &required)
}
