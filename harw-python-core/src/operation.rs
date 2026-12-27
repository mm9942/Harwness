//! First-party operations, their descriptors and the catalog.
//!
//! Every operation is declared once, in [`OperationDescriptor`]. The schema for
//! a model is computed from its contract. Nothing here runs an operation; a
//! worker finds its adapter by [`OperationId`].

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use crate::PyError;
use crate::ids::{ArgName, ColumnName, FileRef, OperationId, StepId};
use crate::ir::{
    ArgSpec, ArgType, ConcurrencyContract, EffectKind, EffectTemplate, InputSpec, OperationCatalog,
    OperationContract, PlanArg, PyNode,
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
        Self::assemble([
            LoadCsv::descriptor()?,
            Filter::descriptor()?,
            GroupSum::descriptor()?,
            ExportCsv::descriptor()?,
        ])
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

fn input(name: &str, accepts: ValueType) -> Result<InputSpec, PyError> {
    Ok(InputSpec {
        name: ArgName::try_new(name)?,
        accepts: BTreeSet::from([accepts]),
        required: true,
    })
}

fn arg<T: PlanArg>(name: &str) -> Result<ArgSpec, PyError> {
    Ok(ArgSpec {
        name: ArgName::try_new(name)?,
        ty: T::TYPE,
        required: true,
    })
}

/// Reads a CSV file into a dataset.
#[derive(Debug, Clone, Copy)]
pub struct LoadCsv;

impl LoadCsv {
    const ID: &str = "dataset.load_csv@1";
    const SOURCE: &str = "source";

    /// One step with this operation.
    ///
    /// # Errors
    /// Only if the declaration is wrong.
    pub fn node(id: StepId, source: FileRef) -> Result<PyNode, PyError> {
        PyNode::new(id, Self::ID.parse()?)
            .with_input(ArgName::try_new(Self::SOURCE)?, ValueRef::File(source))
    }

    /// The declaration.
    ///
    /// # Errors
    /// Only if the declaration is wrong.
    pub fn descriptor() -> Result<OperationDescriptor, PyError> {
        let contract = OperationContract::new(
            Self::ID.parse()?,
            [input(Self::SOURCE, ValueType::File)?],
            [],
            ValueType::Dataset,
            EffectTemplate::new([EffectKind::ReadFile]),
            ConcurrencyContract::IndependentInputs,
        )?;
        Ok(OperationDescriptor::new(
            contract,
            "Reads a CSV file into a dataset.",
        ))
    }
}

/// Keeps the rows that satisfy a condition.
#[derive(Debug, Clone, Copy)]
pub struct Filter;

impl Filter {
    const ID: &str = "dataset.filter@1";
    const DATA: &str = "data";
    const PREDICATE: &str = "predicate";

    /// One step with this operation.
    ///
    /// # Errors
    /// Only if the declaration is wrong.
    pub fn node(id: StepId, data: StepId, predicate: Expr) -> Result<PyNode, PyError> {
        PyNode::new(id, Self::ID.parse()?)
            .with_input(ArgName::try_new(Self::DATA)?, ValueRef::Step(data))?
            .with_arg(ArgName::try_new(Self::PREDICATE)?, predicate)
    }

    /// The declaration.
    ///
    /// # Errors
    /// Only if the declaration is wrong.
    pub fn descriptor() -> Result<OperationDescriptor, PyError> {
        let contract = OperationContract::new(
            Self::ID.parse()?,
            [input(Self::DATA, ValueType::Dataset)?],
            [arg::<Expr>(Self::PREDICATE)?],
            ValueType::Dataset,
            EffectTemplate::new([EffectKind::ReadArtifact]),
            ConcurrencyContract::IndependentInputs,
        )?;
        Ok(OperationDescriptor::new(
            contract,
            "Keeps the rows that satisfy a condition.",
        ))
    }
}

/// Groups rows by columns and sums one column per group.
#[derive(Debug, Clone, Copy)]
pub struct GroupSum;

impl GroupSum {
    const ID: &str = "dataset.group_sum@1";
    const DATA: &str = "data";
    const BY: &str = "by";
    const COLUMN: &str = "column";

    /// One step with this operation.
    ///
    /// # Errors
    /// Only if the declaration is wrong.
    pub fn node(
        id: StepId,
        data: StepId,
        by: Vec<ColumnName>,
        column: ColumnName,
    ) -> Result<PyNode, PyError> {
        PyNode::new(id, Self::ID.parse()?)
            .with_input(ArgName::try_new(Self::DATA)?, ValueRef::Step(data))?
            .with_arg(ArgName::try_new(Self::BY)?, by)?
            .with_arg(ArgName::try_new(Self::COLUMN)?, column)
    }

    /// The declaration.
    ///
    /// # Errors
    /// Only if the declaration is wrong.
    pub fn descriptor() -> Result<OperationDescriptor, PyError> {
        let contract = OperationContract::new(
            Self::ID.parse()?,
            [input(Self::DATA, ValueType::Dataset)?],
            [
                arg::<Vec<ColumnName>>(Self::BY)?,
                arg::<ColumnName>(Self::COLUMN)?,
            ],
            ValueType::Dataset,
            EffectTemplate::new([EffectKind::ReadArtifact]),
            ConcurrencyContract::IndependentInputs,
        )?;
        Ok(OperationDescriptor::new(
            contract,
            "Groups rows by columns and sums one column per group.",
        ))
    }
}

/// Writes a dataset as a CSV artifact.
#[derive(Debug, Clone, Copy)]
pub struct ExportCsv;

impl ExportCsv {
    const ID: &str = "dataset.export_csv@1";
    const DATA: &str = "data";

    /// One step with this operation.
    ///
    /// # Errors
    /// Only if the declaration is wrong.
    pub fn node(id: StepId, data: StepId) -> Result<PyNode, PyError> {
        PyNode::new(id, Self::ID.parse()?)
            .with_input(ArgName::try_new(Self::DATA)?, ValueRef::Step(data))
    }

    /// The declaration.
    ///
    /// # Errors
    /// Only if the declaration is wrong.
    pub fn descriptor() -> Result<OperationDescriptor, PyError> {
        let contract = OperationContract::new(
            Self::ID.parse()?,
            [input(Self::DATA, ValueType::Dataset)?],
            [],
            ValueType::Artifact,
            EffectTemplate::new([EffectKind::ReadArtifact, EffectKind::WriteArtifact]),
            ConcurrencyContract::Serial,
        )?;
        Ok(OperationDescriptor::new(
            contract,
            "Writes a dataset as a CSV artifact.",
        ))
    }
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
