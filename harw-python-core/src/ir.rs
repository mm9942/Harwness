//! The plan draft, its strict decoder, limits and operation contracts.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::marker::PhantomData;
use std::num::{NonZeroU32, NonZeroU64};

use serde::de::{Error as _, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::PyError;
use crate::ids::{ArgName, ColumnName, EnvRevisionId, FileRef, OperationId, StepId};
use crate::value::{ArgValue, Expr, FiniteF64, Literal, ScalarType, ValueRef, ValueType};

/// Longest parser message kept in [`PyError::Decode`], in characters.
const MAX_DECODE_DETAIL: usize = 240;

/// Version of the plan schema. An unknown number does not decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaVersion {
    /// The only version so far.
    V1,
}

impl SchemaVersion {
    /// The number used on the wire and in the digest.
    #[must_use]
    pub const fn number(self) -> u32 {
        match self {
            Self::V1 => 1,
        }
    }

    const fn from_number(number: u64) -> Option<Self> {
        match number {
            1 => Some(Self::V1),
            _ => None,
        }
    }
}

impl Serialize for SchemaVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u32(self.number())
    }
}

impl<'de> Deserialize<'de> for SchemaVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let found = u64::deserialize(deserializer)?;
        Self::from_number(found)
            .ok_or_else(|| D::Error::custom(PyError::UnsupportedSchemaVersion { found }))
    }
}

/// Declares structs that decode from named fields only.
///
/// A derived decoder would also take a bare list of values, where swapped
/// numbers go unnoticed. The derive therefore sits on a private twin with the
/// same fields, which only ever sees a map.
macro_rules! named_fields {
    ($(
        $(#[$attr:meta])*
        $vis:vis struct $name:ident {
            $($(#[$field_attr:meta])* $field_vis:vis $field:ident: $ty:ty,)+
        }
    )+) => {
        $(
            $(#[$attr])*
            $vis struct $name {
                $($(#[$field_attr])* $field_vis $field: $ty,)+
            }

            impl<'de> serde::Deserialize<'de> for $name {
                fn deserialize<D: serde::Deserializer<'de>>(
                    deserializer: D,
                ) -> Result<Self, D::Error> {
                    #[derive(serde::Deserialize)]
                    #[serde(deny_unknown_fields)]
                    struct Twin {
                        $($(#[$field_attr])* $field: $ty,)+
                    }

                    struct Named;

                    impl<'de> serde::de::Visitor<'de> for Named {
                        type Value = Twin;

                        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                            f.write_str("an object with named fields")
                        }

                        fn visit_map<A: serde::de::MapAccess<'de>>(
                            self,
                            access: A,
                        ) -> Result<Self::Value, A::Error> {
                            serde::Deserialize::deserialize(
                                serde::de::value::MapAccessDeserializer::new(access),
                            )
                        }
                    }

                    let Twin { $($field),+ } = deserializer.deserialize_map(Named)?;
                    Ok(Self { $($field),+ })
                }
            }
        )+
    };
}
pub(crate) use named_fields;

named_fields! {
    /// An unchecked plan. Anyone may build or edit one; it means nothing until
    /// [`validate`](crate::validate()) accepts it.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
    pub struct PyPlanDraft {
        /// Schema of this document.
        pub schema_version: SchemaVersion,
        /// The environment revision the plan wants to run in.
        pub requested_env: EnvRevisionId,
        /// The steps. Their order in the list has no meaning.
        pub nodes: Vec<PyNode>,
        /// Which artifacts leave the plan, and under which path.
        pub outputs: Vec<PlanOutput>,
        /// The resources the plan asks for.
        pub requested_bounds: ResourceBounds,
    }
}

named_fields! {
    /// One step of a plan.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
    pub struct PyNode {
        /// Unique within the plan.
        pub id: StepId,
        /// What the step does.
        pub operation: OperationId,
        /// Data the step works on.
        #[serde(
            default,
            skip_serializing_if = "BTreeMap::is_empty",
            deserialize_with = "unique_map"
        )]
        pub inputs: BTreeMap<ArgName, ValueRef>,
        /// Parameters of the operation.
        #[serde(
            default,
            skip_serializing_if = "BTreeMap::is_empty",
            deserialize_with = "unique_map"
        )]
        pub args: BTreeMap<ArgName, ArgValue>,
        /// Steps that must finish first although no data flows from them.
        #[serde(
            default,
            skip_serializing_if = "BTreeSet::is_empty",
            deserialize_with = "unique_set"
        )]
        pub depends_on: BTreeSet<StepId>,
    }
}

impl PyNode {
    /// A step without inputs, arguments or explicit dependencies.
    #[must_use]
    pub const fn new(id: StepId, operation: OperationId) -> Self {
        Self {
            id,
            operation,
            inputs: BTreeMap::new(),
            args: BTreeMap::new(),
            depends_on: BTreeSet::new(),
        }
    }

    /// Adds an input. Whether the operation has it is checked by
    /// [`validate`](crate::validate()).
    ///
    /// # Errors
    /// [`PyError::DuplicateParameter`] if the step already has this input.
    pub fn with_input(mut self, name: ArgName, value: ValueRef) -> Result<Self, PyError> {
        if self.inputs.contains_key(&name) {
            return Err(self.duplicate_parameter(name));
        }
        self.inputs.insert(name, value);
        Ok(self)
    }

    /// Adds an argument. Whether the operation has it is checked by
    /// [`validate`](crate::validate()).
    ///
    /// # Errors
    /// [`PyError::DuplicateParameter`] if the step already has this argument.
    pub fn with_arg(mut self, name: ArgName, value: impl PlanArg) -> Result<Self, PyError> {
        if self.args.contains_key(&name) {
            return Err(self.duplicate_parameter(name));
        }
        self.args.insert(name, value.into_arg());
        Ok(self)
    }

    /// Reads an argument as exactly `T`. Nothing is converted. `None` means
    /// that the step does not have the argument.
    ///
    /// # Errors
    /// [`PyError::TypeMismatch`] if the argument has another type.
    pub fn arg<T: PlanArg>(&self, name: &ArgName) -> Result<Option<T>, PyError> {
        let Some(value) = self.args.get(name) else {
            return Ok(None);
        };
        match T::from_arg(value) {
            Some(value) => Ok(Some(value)),
            None => Err(PyError::TypeMismatch {
                step: self.id.clone(),
                name: name.clone(),
            }),
        }
    }

    fn duplicate_parameter(self, name: ArgName) -> PyError {
        PyError::DuplicateParameter {
            step: self.id,
            name,
        }
    }
}

named_fields! {
    /// An artifact that leaves the plan.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
    pub struct PlanOutput {
        /// The step that produces the artifact.
        pub step: StepId,
        /// The requested path. It may not be an input file of the plan.
        pub target: FileRef,
        /// Whether the draft asks to overwrite a file that already exists under
        /// `target`. Missing means `false`. It is a request, not a permission;
        /// [`freeze`](crate::freeze) holds it against the state the host saw.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub replace_existing: bool,
    }
}

named_fields! {
    /// Resources of one execution. Used both for what a draft requests and for
    /// what the host allows. Zero does not decode.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
    pub struct ResourceBounds {
        /// Elapsed time in milliseconds.
        pub wall_time_ms: NonZeroU64,
        /// Processor time in milliseconds.
        pub cpu_time_ms: NonZeroU64,
        /// Memory in bytes.
        pub memory_bytes: NonZeroU64,
        /// All outputs together in bytes.
        pub output_bytes: NonZeroU64,
        /// Processes and threads.
        pub max_processes: NonZeroU32,
        /// Steps running at the same time.
        pub max_parallel_steps: NonZeroU32,
    }
}

/// Limits on the size and shape of a plan.
///
/// There is no `Default`: a host chooses [`GraphBounds::STANDARD`] or its own
/// numbers explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphBounds {
    /// Length of a draft as JSON in bytes. Decoding checks the received bytes
    /// before parsing; validation checks the compact form, so that every
    /// checked draft can be stored and decoded again.
    pub max_draft_bytes: u32,
    /// Number of steps.
    pub max_steps: u32,
    /// Number of outputs.
    pub max_outputs: u32,
    /// Distinct steps one step may wait for.
    pub max_fan_in: u32,
    /// Distinct steps that may wait for one step.
    pub max_fan_out: u32,
    /// Steps on the longest path.
    pub max_depth: u32,
    /// Constants, column names and references of one step in bytes.
    pub max_arg_bytes: u32,
    /// Nodes in one expression.
    pub max_expression_nodes: u32,
    /// Nesting of one expression. Never more than
    /// [`MAX_EXPRESSION_DEPTH`](crate::MAX_EXPRESSION_DEPTH) applies.
    pub max_expression_depth: u32,
}

impl GraphBounds {
    /// Conservative limits for plans written by a model or a person.
    pub const STANDARD: Self = Self {
        max_draft_bytes: 256 * 1024,
        max_steps: 64,
        max_outputs: 16,
        max_fan_in: 16,
        max_fan_out: 16,
        max_depth: 32,
        max_arg_bytes: 64 * 1024,
        max_expression_nodes: 256,
        max_expression_depth: 16,
    };
}

/// Everything the host limits when it validates a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionBounds {
    /// Limits on the plan itself.
    pub graph: GraphBounds,
    /// The most a plan may request.
    pub resources: ResourceBounds,
}

/// Decodes a draft from JSON.
///
/// The length limit applies before parsing. Unknown fields, variants and
/// versions, repeated fields and keys, and trailing data are refused. The
/// result is still unchecked.
///
/// # Errors
/// [`PyError::LimitExceeded`], [`PyError::UnsupportedSchemaVersion`] or
/// [`PyError::Decode`].
pub fn decode_draft(bytes: &[u8], bounds: &GraphBounds) -> Result<PyPlanDraft, PyError> {
    /// Reads only the version, so that a newer document is reported as newer
    /// and not as malformed.
    #[derive(Deserialize)]
    struct Probe {
        schema_version: u64,
    }

    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > u64::from(bounds.max_draft_bytes) {
        return Err(PyError::LimitExceeded {
            what: "draft bytes",
            limit: bounds.max_draft_bytes.into(),
        });
    }
    let probe: Probe = serde_json::from_slice(bytes).map_err(decode_error)?;
    if SchemaVersion::from_number(probe.schema_version).is_none() {
        return Err(PyError::UnsupportedSchemaVersion {
            found: probe.schema_version,
        });
    }
    serde_json::from_slice(bytes).map_err(decode_error)
}

fn decode_error(error: serde_json::Error) -> PyError {
    PyError::Decode {
        line: error.line(),
        column: error.column(),
        // The parser may quote field names from the document.
        detail: harw_untrusted_text::escape_line(&error.to_string(), MAX_DECODE_DETAIL),
    }
}

/// Reads a map and refuses repeated keys. Serde alone would keep the last
/// value, so a reviewer and the worker could see different plans.
pub(crate) fn unique_map<'de, D, K, V>(deserializer: D) -> Result<BTreeMap<K, V>, D::Error>
where
    D: Deserializer<'de>,
    K: Deserialize<'de> + Ord,
    V: Deserialize<'de>,
{
    struct UniqueMap<K, V>(PhantomData<(K, V)>);

    impl<'de, K, V> Visitor<'de> for UniqueMap<K, V>
    where
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
    {
        type Value = BTreeMap<K, V>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a map without repeated keys")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
            let mut map = BTreeMap::new();
            while let Some((key, value)) = access.next_entry()? {
                if map.insert(key, value).is_some() {
                    return Err(A::Error::custom("repeated key in map"));
                }
            }
            Ok(map)
        }
    }

    deserializer.deserialize_map(UniqueMap(PhantomData))
}

/// Reads a list into a set and refuses repeated entries.
pub(crate) fn unique_set<'de, D, T>(deserializer: D) -> Result<BTreeSet<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Ord,
{
    struct UniqueSet<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de> + Ord> Visitor<'de> for UniqueSet<T> {
        type Value = BTreeSet<T>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a list without repeated entries")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
            let mut set = BTreeSet::new();
            while let Some(entry) = access.next_element()? {
                if !set.insert(entry) {
                    return Err(A::Error::custom("repeated entry in list"));
                }
            }
            Ok(set)
        }
    }

    deserializer.deserialize_seq(UniqueSet(PhantomData))
}

/// Something an operation does outside its own memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EffectKind {
    /// Reads a workspace file named by the plan.
    ReadFile,
    /// Reads stored artifacts, or artifacts and datasets of earlier steps.
    ReadArtifact,
    /// Writes a private, staged artifact.
    WriteArtifact,
    /// Talks to the network.
    Network,
}

/// The effects an operation declares. Never empty inside an
/// [`OperationContract`].
///
/// This is a promise by whoever wrote the operation. It is no permission and
/// no proof; the sandbox and the host's admission enforce the real scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectTemplate(BTreeSet<EffectKind>);

impl EffectTemplate {
    /// Collects the declared effects. An empty declaration is refused when the
    /// contract is built, see [`OperationContract::new`].
    #[must_use]
    pub fn new(effects: impl IntoIterator<Item = EffectKind>) -> Self {
        Self(effects.into_iter().collect())
    }

    /// Whether `effect` is declared.
    #[must_use]
    pub fn contains(&self, effect: EffectKind) -> bool {
        self.0.contains(&effect)
    }

    /// The effects in a fixed order.
    pub fn iter(&self) -> impl Iterator<Item = EffectKind> + '_ {
        self.0.iter().copied()
    }
}

/// Whether independent steps of an operation may overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConcurrencyContract {
    /// Never next to another step of the plan.
    Serial,
    /// Next to other steps if their concrete inputs and outputs do not
    /// conflict. The scheduler still has to check that for each instance.
    IndependentInputs,
}

/// Type of an operation argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArgType {
    /// A constant of exactly this type.
    Scalar(ScalarType),
    /// One column.
    Column,
    /// At least one column, none repeated.
    Columns,
    /// A condition on a row.
    Predicate,
}

mod sealed {
    pub trait Sealed {}
}

/// A Rust type that can be an operation argument.
///
/// This is the only link between a Rust type, its [`ArgType`] and its wire
/// form. A declaration that uses `T::TYPE` and an operation that reads
/// [`PyNode::arg::<T>`](PyNode::arg) with the same `T` therefore agree. Nothing
/// else ties the two together: reading another type is a
/// [`PyError::TypeMismatch`]. The set is closed: a type without an
/// implementation does not compile as an argument.
pub trait PlanArg: sealed::Sealed + Sized {
    /// The type to declare in an [`ArgSpec`].
    const TYPE: ArgType;

    /// The value as it stands in a plan.
    fn into_arg(self) -> ArgValue;

    /// The strict inverse of [`into_arg`](Self::into_arg). `None` if the value
    /// has another type; nothing is converted.
    fn from_arg(value: &ArgValue) -> Option<Self>;
}

macro_rules! plan_args {
    ($( $rust:ty => $arg_type:expr, $pattern:pat => $read:expr, $value:ident => $write:expr; )+) => {
        $(
            impl sealed::Sealed for $rust {}

            impl PlanArg for $rust {
                const TYPE: ArgType = $arg_type;

                fn into_arg(self) -> ArgValue {
                    let $value = self;
                    $write
                }

                fn from_arg(value: &ArgValue) -> Option<Self> {
                    match value {
                        $pattern => Some($read),
                        _ => None,
                    }
                }
            }
        )+
    };
}

plan_args! {
    bool => ArgType::Scalar(ScalarType::Bool),
        ArgValue::Literal(Literal::Bool(v)) => *v, v => ArgValue::Literal(Literal::Bool(v));
    i64 => ArgType::Scalar(ScalarType::Int),
        ArgValue::Literal(Literal::Int(v)) => *v, v => ArgValue::Literal(Literal::Int(v));
    FiniteF64 => ArgType::Scalar(ScalarType::Float),
        ArgValue::Literal(Literal::Float(v)) => *v, v => ArgValue::Literal(Literal::Float(v));
    String => ArgType::Scalar(ScalarType::Text),
        ArgValue::Literal(Literal::Text(v)) => v.clone(), v => ArgValue::Literal(Literal::Text(v));
    ColumnName => ArgType::Column,
        ArgValue::Column(v) => v.clone(), v => ArgValue::Column(v);
    Vec<ColumnName> => ArgType::Columns,
        ArgValue::Columns(v) => v.clone(), v => ArgValue::Columns(v);
    Expr => ArgType::Predicate,
        ArgValue::Expr(v) => v.clone(), v => ArgValue::Expr(v);
}

/// One input of an operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputSpec {
    /// Name on the wire.
    pub name: ArgName,
    /// Accepted types.
    pub accepts: BTreeSet<ValueType>,
    /// Whether the input must be present.
    pub required: bool,
}

/// One argument of an operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgSpec {
    /// Name on the wire.
    pub name: ArgName,
    /// Accepted type.
    pub ty: ArgType,
    /// Whether the argument must be present.
    pub required: bool,
}

/// What the validator needs to know about one operation version.
///
/// The whole contract is part of the plan digest. A published contract is
/// never edited; a change gets a new operation version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationContract {
    // Visible to the crate so that the digest can take the struct apart.
    pub(crate) id: OperationId,
    pub(crate) inputs: BTreeMap<ArgName, InputSpec>,
    pub(crate) args: BTreeMap<ArgName, ArgSpec>,
    pub(crate) output: ValueType,
    pub(crate) effects: EffectTemplate,
    pub(crate) concurrency: ConcurrencyContract,
}

impl OperationContract {
    /// Builds a contract and checks that it does not contradict itself.
    ///
    /// Effects must be declared, and must include what the types already say:
    /// accepting a file means [`EffectKind::ReadFile`], accepting an artifact
    /// or a dataset means [`EffectKind::ReadArtifact`], producing an artifact
    /// means [`EffectKind::WriteArtifact`].
    ///
    /// # Errors
    /// [`PyError::InvalidContract`] if a name repeats (inputs and arguments
    /// share one namespace), an input accepts nothing, no effect is declared,
    /// an implied effect is missing, or the output is a workspace file.
    pub fn new(
        id: OperationId,
        inputs: impl IntoIterator<Item = InputSpec>,
        args: impl IntoIterator<Item = ArgSpec>,
        output: ValueType,
        effects: EffectTemplate,
        concurrency: ConcurrencyContract,
    ) -> Result<Self, PyError> {
        let mut problem = None;
        let mut input_map = BTreeMap::new();
        for spec in inputs {
            if spec.accepts.is_empty() {
                problem = Some("an input accepts no type");
            }
            if input_map.insert(spec.name.clone(), spec).is_some() {
                problem = Some("an input name is repeated");
            }
        }
        let mut arg_map = BTreeMap::new();
        for spec in args {
            if input_map.contains_key(&spec.name)
                || arg_map.insert(spec.name.clone(), spec).is_some()
            {
                problem = Some("an argument name is repeated");
            }
        }
        let accepts = |ty| input_map.values().any(|spec| spec.accepts.contains(&ty));
        if effects.0.is_empty() {
            problem = Some("no effect is declared");
        } else if accepts(ValueType::File) && !effects.contains(EffectKind::ReadFile) {
            problem = Some("an input accepts a file, but reading files is not declared");
        } else if (accepts(ValueType::Artifact) || accepts(ValueType::Dataset))
            && !effects.contains(EffectKind::ReadArtifact)
        {
            problem = Some(
                "an input accepts an artifact or a dataset, but reading artifacts is not declared",
            );
        } else if output == ValueType::Artifact && !effects.contains(EffectKind::WriteArtifact) {
            problem = Some("the output is an artifact, but writing artifacts is not declared");
        } else if output == ValueType::File {
            problem = Some("an operation cannot produce a workspace file, only an artifact");
        }
        if let Some(reason) = problem {
            return Err(PyError::InvalidContract {
                operation: id,
                reason,
            });
        }
        Ok(Self {
            id,
            inputs: input_map,
            args: arg_map,
            output,
            effects,
            concurrency,
        })
    }

    /// The operation version this contract describes. It is also the dispatch
    /// key: the only key under which an implementation is found.
    #[must_use]
    pub const fn id(&self) -> &OperationId {
        &self.id
    }

    /// Inputs by name.
    #[must_use]
    pub const fn inputs(&self) -> &BTreeMap<ArgName, InputSpec> {
        &self.inputs
    }

    /// Arguments by name.
    #[must_use]
    pub const fn args(&self) -> &BTreeMap<ArgName, ArgSpec> {
        &self.args
    }

    /// Type of the result.
    #[must_use]
    pub const fn output(&self) -> ValueType {
        self.output
    }

    /// Declared effects.
    #[must_use]
    pub const fn effects(&self) -> &EffectTemplate {
        &self.effects
    }

    /// Declared concurrency.
    #[must_use]
    pub const fn concurrency(&self) -> ConcurrencyContract {
        self.concurrency
    }
}

/// Answers which operations exist.
///
/// The validator treats `None` as an unknown operation and refuses the plan.
/// It also refuses a contract whose id is not the one it asked for.
pub trait OperationCatalog {
    /// The contract of exactly this operation version.
    fn contract(&self, id: &OperationId) -> Option<&OperationContract>;
}

impl OperationCatalog for BTreeMap<OperationId, OperationContract> {
    fn contract(&self, id: &OperationId) -> Option<&OperationContract> {
        self.get(id)
    }
}

/// Collects contracts, possibly from several sources, into one catalog.
///
/// # Errors
/// [`PyError::DuplicateOperation`] if an operation version appears twice, even
/// with an equal contract.
pub fn assemble_catalog(
    contracts: impl IntoIterator<Item = OperationContract>,
) -> Result<BTreeMap<OperationId, OperationContract>, PyError> {
    let mut catalog = BTreeMap::new();
    for contract in contracts {
        let id = contract.id.clone();
        if catalog.insert(id.clone(), contract).is_some() {
            return Err(PyError::DuplicateOperation { operation: id });
        }
    }
    Ok(catalog)
}
