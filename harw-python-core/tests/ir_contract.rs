//! Contract tests of the plan model, through the public API only.
//!
//! Every rejection starts from [`Fixture::new`] or [`CSV_PLAN`], which is first
//! asserted to be accepted, and then changes one thing. That is the
//! counter-check: the refusal can only come from the change.

use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU16, NonZeroU32, NonZeroU64};
use std::str::FromStr;

use harw_digest::ContentDigest;
use harw_python_core::{
    AdapterId, AdapterIdentity, ArgName, ArgSpec, ArgType, ArgValue, ArtifactId, ArtifactRef,
    CheckedDraft, ColumnName, ConcurrencyContract, EffectKind, EffectTemplate, EgressTarget,
    EnvRevisionId, ExecutionBounds, Expr, FileRef, FiniteF64, FrozenPlan, GraphBounds, HostName,
    IdKind, InputSpec, InvalidId, Literal, LiveObjectId, MAX_EGRESS_TARGETS, MAX_EXPRESSION_DEPTH,
    MAX_FLOAT_TEXT, MediaType, NetworkScope, OperationCatalog, OperationContract, OperationId,
    OperationName, PlanArg, PlanId, PlanOutput, PyError, PyNode, PyPlanDraft, ResolvedBindings,
    ResolvedEnv, ResolvedFile, ResourceBounds, ScalarType, SchemaVersion, StepId, TargetState,
    ValueRef, ValueType, assemble_catalog, decode_draft, freeze, validate,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

harw_test_support::define_test_error!(
    pub(crate),
    Plan(PyError) => "plan",
    Id(InvalidId) => "id",
    Json(serde_json::Error) => "json"
);

const LOAD: &str = "dataset.load_csv@1";
const FILTER: &str = "dataset.filter@1";
const GROUP_SUM: &str = "dataset.group_sum@1";
const EXPORT: &str = "dataset.export_csv@1";
const PROBE: &str = "dataset.probe@1";

/// Digest of the baseline. If it changes, stored plans and reviews no longer
/// match: that needs a new schema version, not a new literal. The output policy
/// was added to version 1 before any host used it.
const GOLDEN_DIGEST: &str = "63125b0891e9d5e33916126cacb20bdd38fb257acab12f01437f3a3864817590";

/// The baseline as a model would send it.
const CSV_PLAN: &str = r#"{
  "schema_version": 1,
  "requested_env": "analysis@rev3",
  "nodes": [
    {"id": "table", "operation": "dataset.load_csv@1",
     "inputs": {"source": {"file": "orders.csv"}}},
    {"id": "paid", "operation": "dataset.filter@1",
     "inputs": {"data": {"step": "table"}},
     "args": {"predicate": {"expr": {"eq": {
       "left": {"column": "status"}, "right": {"literal": {"text": "paid"}}}}}}},
    {"id": "totals", "operation": "dataset.group_sum@1",
     "inputs": {"data": {"step": "paid"}},
     "args": {"by": {"columns": ["customer"]}, "value": {"column": "amount"}}},
    {"id": "summary", "operation": "dataset.export_csv@1",
     "inputs": {"data": {"step": "totals"}}}
  ],
  "outputs": [{"step": "summary", "target": "summary.csv"}],
  "requested_bounds": {"wall_time_ms": 60000, "cpu_time_ms": 50000,
    "memory_bytes": 268435456, "output_bytes": 1048576,
    "max_processes": 2, "max_parallel_steps": 1}
}"#;

// ---------------------------------------------------------------- fixtures

fn id<T: FromStr<Err = InvalidId>>(text: &str) -> TestResult<T> {
    Ok(text.parse()?)
}

fn nz64(value: u64) -> TestResult<NonZeroU64> {
    NonZeroU64::new(value).ok_or_else(missing("non-zero u64"))
}

fn nz32(value: u32) -> TestResult<NonZeroU32> {
    NonZeroU32::new(value).ok_or_else(missing("non-zero u32"))
}

fn column(name: &str) -> TestResult<Expr> {
    Ok(Expr::Column(id(name)?))
}

fn columns(names: &[&str]) -> TestResult<ArgValue> {
    let names: TestResult<Vec<ColumnName>> = names.iter().map(|name| id(name)).collect();
    Ok(ArgValue::Columns(names?))
}

fn is_null(name: &str) -> TestResult<Expr> {
    Ok(Expr::IsNull(id(name)?))
}

fn eq(left: Expr, right: Expr) -> Expr {
    Expr::Eq {
        left: Box::new(left),
        right: Box::new(right),
    }
}

fn text(value: &str) -> Literal {
    Literal::Text(value.to_owned())
}

fn float(value: f64) -> TestResult<Literal> {
    Ok(Literal::Float(FiniteF64::new(value)?))
}

fn step_ref(step: &str) -> TestResult<ValueRef> {
    Ok(ValueRef::Step(id(step)?))
}

fn output(step: &str, target: &str) -> TestResult<PlanOutput> {
    Ok(PlanOutput {
        step: id(step)?,
        target: id(target)?,
        replace_existing: false,
    })
}

fn node(
    step: &str,
    operation: &str,
    inputs: impl IntoIterator<Item = (&'static str, ValueRef)>,
    args: impl IntoIterator<Item = (&'static str, ArgValue)>,
) -> TestResult<PyNode> {
    let mut node = PyNode {
        id: id(step)?,
        operation: id(operation)?,
        inputs: BTreeMap::new(),
        args: BTreeMap::new(),
        depends_on: BTreeSet::new(),
    };
    for (name, value) in inputs {
        node.inputs.insert(id(name)?, value);
    }
    for (name, value) in args {
        node.args.insert(id(name)?, value);
    }
    Ok(node)
}

fn input(
    name: &str,
    accepts: impl IntoIterator<Item = ValueType>,
    required: bool,
) -> TestResult<InputSpec> {
    Ok(InputSpec {
        name: id(name)?,
        accepts: accepts.into_iter().collect(),
        required,
    })
}

fn arg(name: &str, ty: ArgType, required: bool) -> TestResult<ArgSpec> {
    Ok(ArgSpec {
        name: id(name)?,
        ty,
        required,
    })
}

/// The editable arguments of [`OperationContract::new`].
struct Contract {
    id: OperationId,
    inputs: Vec<InputSpec>,
    args: Vec<ArgSpec>,
    output: ValueType,
    effects: Vec<EffectKind>,
    concurrency: ConcurrencyContract,
}

impl Contract {
    fn build(&self) -> Result<OperationContract, PyError> {
        OperationContract::new(
            self.id.clone(),
            self.inputs.clone(),
            self.args.clone(),
            self.output,
            EffectTemplate::new(self.effects.iter().copied()),
            self.concurrency,
        )
    }
}

fn csv_contracts() -> TestResult<Vec<Contract>> {
    use ConcurrencyContract::IndependentInputs;
    use EffectKind::{ReadArtifact, ReadFile, WriteArtifact};
    Ok(vec![
        Contract {
            id: id(LOAD)?,
            inputs: vec![input(
                "source",
                [ValueType::File, ValueType::Artifact],
                true,
            )?],
            args: vec![],
            output: ValueType::Dataset,
            effects: vec![ReadFile, ReadArtifact],
            concurrency: IndependentInputs,
        },
        Contract {
            id: id(FILTER)?,
            inputs: vec![input("data", [ValueType::Dataset], true)?],
            args: vec![arg("predicate", ArgType::Predicate, true)?],
            output: ValueType::Dataset,
            effects: vec![ReadArtifact],
            concurrency: IndependentInputs,
        },
        Contract {
            id: id(GROUP_SUM)?,
            inputs: vec![input("data", [ValueType::Dataset], true)?],
            args: vec![
                arg("by", ArgType::Columns, true)?,
                arg("value", ArgType::Column, true)?,
            ],
            output: ValueType::Dataset,
            effects: vec![ReadArtifact],
            concurrency: IndependentInputs,
        },
        Contract {
            id: id(EXPORT)?,
            inputs: vec![input("data", [ValueType::Dataset], true)?],
            args: vec![],
            output: ValueType::Artifact,
            effects: vec![ReadArtifact, WriteArtifact],
            concurrency: IndependentInputs,
        },
    ])
}

fn csv_draft() -> TestResult<PyPlanDraft> {
    Ok(PyPlanDraft {
        schema_version: SchemaVersion::V1,
        requested_env: id("analysis@rev3")?,
        nodes: vec![
            node(
                "table",
                LOAD,
                [("source", ValueRef::File(id("orders.csv")?))],
                [],
            )?,
            node(
                "paid",
                FILTER,
                [("data", step_ref("table")?)],
                [(
                    "predicate",
                    ArgValue::Expr(eq(column("status")?, Expr::Literal(text("paid")))),
                )],
            )?,
            node(
                "totals",
                GROUP_SUM,
                [("data", step_ref("paid")?)],
                [
                    ("by", columns(&["customer"])?),
                    ("value", ArgValue::Column(id("amount")?)),
                ],
            )?,
            node("summary", EXPORT, [("data", step_ref("totals")?)], [])?,
        ],
        outputs: vec![output("summary", "summary.csv")?],
        requested_bounds: ResourceBounds {
            wall_time_ms: nz64(60_000)?,
            cpu_time_ms: nz64(50_000)?,
            memory_bytes: nz64(268_435_456)?,
            output_bytes: nz64(1_048_576)?,
            max_processes: nz32(2)?,
            max_parallel_steps: nz32(1)?,
        },
    })
}

fn adapter(operation: &str) -> TestResult<AdapterIdentity> {
    Ok(AdapterIdentity {
        id: id("pandas-csv@2.2")?,
        digest: ContentDigest::of(operation.as_bytes()),
    })
}

/// Everything that goes into one frozen plan, open for edits.
struct Fixture {
    draft: PyPlanDraft,
    contracts: Vec<Contract>,
    bounds: ExecutionBounds,
    bindings: ResolvedBindings,
}

impl Fixture {
    /// The CSV example: load, filter, group and sum, export. The host allows
    /// exactly the resources the plan requests.
    fn new() -> TestResult<Self> {
        let draft = csv_draft()?;
        let mut adapters = BTreeMap::new();
        for operation in [LOAD, FILTER, GROUP_SUM, EXPORT] {
            adapters.insert(id(operation)?, adapter(operation)?);
        }
        Ok(Self {
            contracts: csv_contracts()?,
            bounds: ExecutionBounds {
                graph: GraphBounds::STANDARD,
                resources: draft.requested_bounds,
            },
            bindings: ResolvedBindings {
                env: ResolvedEnv {
                    revision: draft.requested_env.clone(),
                    manifest: ContentDigest::of(b"manifest"),
                },
                worker: ContentDigest::of(b"worker"),
                adapters,
                files: BTreeMap::from([(
                    id("orders.csv")?,
                    ResolvedFile {
                        digest: ContentDigest::of(b"orders"),
                        size_bytes: 6,
                    },
                )]),
                outputs: BTreeMap::from([(id("summary.csv")?, TargetState::Absent)]),
                network: NetworkScope::Denied,
            },
            draft,
        })
    }

    fn check(&self) -> Result<CheckedDraft, PyError> {
        let contracts: Result<Vec<_>, _> = self.contracts.iter().map(Contract::build).collect();
        validate(
            self.draft.clone(),
            &assemble_catalog(contracts?)?,
            &self.bounds,
        )
    }

    fn freeze(&self) -> Result<FrozenPlan, PyError> {
        freeze(self.check()?, self.bindings.clone())
    }

    fn node(&mut self, step: &str) -> TestResult<&mut PyNode> {
        self.draft
            .nodes
            .iter_mut()
            .find(|node| node.id == step)
            .ok_or_else(missing("step"))
    }

    fn contract(&mut self, operation: &str) -> TestResult<&mut Contract> {
        self.contracts
            .iter_mut()
            .find(|contract| contract.id.to_string() == operation)
            .ok_or_else(missing("contract"))
    }

    fn set_input(&mut self, step: &str, name: &str, value: ValueRef) -> TestResult {
        self.node(step)?.inputs.insert(id(name)?, value);
        Ok(())
    }

    fn set_arg(&mut self, step: &str, name: &str, value: ArgValue) -> TestResult {
        self.node(step)?.args.insert(id(name)?, value);
        Ok(())
    }

    fn set_predicate(&mut self, expr: Expr) -> TestResult {
        self.set_arg("paid", "predicate", ArgValue::Expr(expr))
    }

    /// Adds a second export of `data` under `target`.
    fn add_export(&mut self, step: &str, data: &str, target: &str) -> TestResult {
        let export = node(step, EXPORT, [("data", step_ref(data)?)], [])?;
        self.draft.nodes.push(export);
        self.add_output(step, target)
    }

    /// Requests the artifact of `step` under `target`, which does not exist.
    fn add_output(&mut self, step: &str, target: &str) -> TestResult {
        self.draft.outputs.push(output(step, target)?);
        self.bindings
            .outputs
            .insert(id(target)?, TargetState::Absent);
        Ok(())
    }

    /// Moves the first output, and its bound state, to `target`.
    fn retarget(&mut self, target: &str) -> TestResult {
        let first = self.draft.outputs.first_mut();
        let first = first.ok_or_else(missing("output"))?;
        let old = std::mem::replace(&mut first.target, id(target)?);
        let state = self.bindings.outputs.remove(&old);
        self.bindings
            .outputs
            .insert(id(target)?, state.ok_or_else(missing("state"))?);
        Ok(())
    }

    /// Adds a step whose optional inputs `first` and `second` and optional
    /// arguments `low` and `high` can be set freely.
    fn add_probe(
        &mut self,
        ty: ArgType,
        inputs: impl IntoIterator<Item = (&'static str, ValueRef)>,
        args: impl IntoIterator<Item = (&'static str, ArgValue)>,
    ) -> TestResult {
        let accepts = [
            ValueType::Artifact,
            ValueType::Scalar(ScalarType::Bool),
            ValueType::Scalar(ScalarType::Int),
            ValueType::Scalar(ScalarType::Float),
            ValueType::Scalar(ScalarType::Text),
        ];
        self.contracts.push(Contract {
            id: id(PROBE)?,
            inputs: vec![
                input("first", accepts, false)?,
                input("second", accepts, false)?,
            ],
            args: vec![arg("low", ty, false)?, arg("high", ty, false)?],
            output: ValueType::Dataset,
            effects: vec![EffectKind::ReadArtifact],
            concurrency: ConcurrencyContract::Serial,
        });
        self.bindings.adapters.insert(id(PROBE)?, adapter(PROBE)?);
        self.draft.nodes.push(node("probe", PROBE, inputs, args)?);
        Ok(())
    }

    /// Changes one operation id in the catalog, the draft and the bindings.
    fn rename_operation(&mut self, from: &str, to: &str) -> TestResult {
        let (old, new): (OperationId, OperationId) = (id(from)?, id(to)?);
        self.contract(from)?.id = new.clone();
        for node in &mut self.draft.nodes {
            if node.operation == old {
                node.operation = new.clone();
            }
        }
        let bound = self.bindings.adapters.remove(&old);
        self.bindings
            .adapters
            .insert(new, bound.ok_or_else(missing("adapter"))?);
        Ok(())
    }

    /// Lets the filter declare network use and binds the given targets.
    fn bind_egress(&mut self, targets: impl IntoIterator<Item = EgressTarget>) -> TestResult {
        self.contract(FILTER)?.effects.push(EffectKind::Network);
        self.bindings.network = NetworkScope::Egress(targets.into_iter().collect());
        Ok(())
    }
}

fn target(host: &str, port: u16) -> TestResult<EgressTarget> {
    Ok(EgressTarget {
        host: id(host)?,
        port: NonZeroU16::new(port).ok_or_else(missing("port"))?,
    })
}

fn stored_artifact() -> TestResult<ArtifactRef> {
    Ok(ArtifactRef {
        id: id("orders-2026")?,
        version: nz32(1)?,
        digest: ContentDigest::of(b"artifact"),
        media_type: id("text/csv")?,
        size_bytes: 8,
    })
}

/// Asserts that the baseline freezes, applies one change and returns the
/// refusal, or `None` if the changed plan was accepted.
fn refusal(change: impl FnOnce(&mut Fixture) -> TestResult) -> TestResult<Option<PyError>> {
    let mut fixture = Fixture::new()?;
    assert_eq!(fixture.freeze().err(), None, "the baseline must be valid");
    change(&mut fixture)?;
    Ok(fixture.freeze().err())
}

/// [`CSV_PLAN`] with one unique piece of text replaced.
fn edited(from: &str, to: &str) -> String {
    assert_eq!(CSV_PLAN.matches(from).count(), 1, "`{from}` is not unique");
    CSV_PLAN.replacen(from, to, 1)
}

fn decode(bytes: &[u8]) -> Result<PyPlanDraft, PyError> {
    decode_draft(bytes, &GraphBounds::STANDARD)
}

/// Asserts that [`CSV_PLAN`] decodes, and that `bytes` are refused with a
/// decode error whose detail contains `expected`.
fn assert_decode_error(bytes: &[u8], expected: &str) {
    assert_eq!(decode(CSV_PLAN.as_bytes()).err(), None);
    let result = decode(bytes);
    assert!(
        matches!(&result, Err(PyError::Decode { line, detail, .. })
            if *line >= 1 && detail.contains(expected)),
        "expected a decode error with `{expected}`, got {result:?}"
    );
}

fn malformed(kind: IdKind) -> Option<InvalidId> {
    Some(InvalidId::Malformed { kind })
}

// ---------------------------------------------------------------- baseline

#[test]
fn accepts_the_csv_plan() -> TestResult {
    let fixture = Fixture::new()?;
    let frozen = fixture.freeze()?;
    let checked = frozen.checked();
    assert_eq!(checked.draft(), &fixture.draft);
    assert_eq!(
        checked.execution_order(),
        ["table", "paid", "totals", "summary"]
    );
    assert_eq!(
        checked.requested_files(),
        &BTreeSet::from([id("orders.csv")?])
    );
    assert_eq!(checked.contracts().len(), 4);
    assert_eq!(frozen.bindings(), &fixture.bindings);
    Ok(())
}

#[test]
fn wire_and_typed_plans_are_equal() -> TestResult {
    let typed = csv_draft()?;
    assert_eq!(decode(CSV_PLAN.as_bytes())?, typed);
    assert_eq!(decode(&serde_json::to_vec(&typed)?)?, typed);
    Ok(())
}

// ---------------------------------------------------------------- decoding

#[test]
fn rejects_unknown_schema_and_fields() {
    let version = r#""schema_version": 1"#;
    // A newer document is reported as newer even if it has new fields.
    for newer in [
        r#""schema_version": 2"#,
        r#""schema_version": 2, "extra": 1"#,
    ] {
        assert_eq!(
            decode(edited(version, newer).as_bytes()),
            Err(PyError::UnsupportedSchemaVersion { found: 2 })
        );
    }
    for (from, to) in [
        (version, r#""schema_version": 1, "extra": 1"#),
        (r#"{"id": "table","#, r#"{"extra": 1, "id": "table","#),
        (
            r#"[{"step": "summary","#,
            r#"[{"extra": 1, "step": "summary","#,
        ),
        (r#"{"wall_time_ms""#, r#"{"extra": 1, "wall_time_ms""#),
        (r#""left":"#, r#""extra": 1, "left":"#),
    ] {
        assert_decode_error(edited(from, to).as_bytes(), "unknown field `extra`");
    }
}

#[test]
fn rejects_unknown_and_ambiguous_variants() {
    let file = r#"{"file": "orders.csv"}"#;
    assert_decode_error(
        edited(file, r#"{"url": "orders.csv"}"#).as_bytes(),
        "unknown variant `url`",
    );
    assert_decode_error(
        edited(file, r#"{"file": "orders.csv", "step": "paid"}"#).as_bytes(),
        "expected",
    );
    // Expressions are data: there is no variant for source text.
    assert_decode_error(
        edited(r#"{"column": "status"}"#, r#"{"python": "status"}"#).as_bytes(),
        "unknown variant `python`",
    );
}

#[test]
fn rejects_incomplete_and_trailing_documents() {
    assert_decode_error(
        edited(r#""requested_env": "analysis@rev3","#, "").as_bytes(),
        "missing field `requested_env`",
    );
    assert_decode_error(format!("{CSV_PLAN} {{}}").as_bytes(), "trailing characters");
    assert_decode_error(b"", "EOF");
    for (from, to) in [
        (r#""wall_time_ms": 60000"#, r#""wall_time_ms": 0"#),
        (r#""max_processes": 2"#, r#""max_processes": 0"#),
    ] {
        assert_decode_error(edited(from, to).as_bytes(), "nonzero");
    }
}

#[test]
fn rejects_repeated_json_keys_in_plans() {
    let inputs = r#"{"source": {"file": "orders.csv"}}"#;
    let args = r#""by": {"columns": ["customer"]}"#;
    for (from, to, expected) in [
        (
            inputs,
            r#"{"source": {"file": "orders.csv"}, "source": {"file": "other.csv"}}"#,
            "repeated key",
        ),
        (
            args,
            r#""by": {"columns": ["customer"]}, "by": {"columns": ["region"]}"#,
            "repeated key",
        ),
        (
            r#""inputs": {"data": {"step": "totals"}}"#,
            r#""inputs": {"data": {"step": "totals"}}, "depends_on": ["paid", "paid"]"#,
            "repeated entry",
        ),
        (
            r#""requested_env": "analysis@rev3""#,
            r#""requested_env": "analysis@rev3", "requested_env": "analysis@rev4""#,
            "duplicate field `requested_env`",
        ),
        (
            r#""schema_version": 1"#,
            r#""schema_version": 1, "schema_version": 1"#,
            "duplicate field `schema_version`",
        ),
    ] {
        assert_decode_error(edited(from, to).as_bytes(), expected);
    }
}

#[test]
fn rejects_repeated_and_unknown_json_keys_in_bindings() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.bind_egress([target("data.example", 443)?])?;
    let json = serde_json::to_string(&fixture.bindings)?;
    assert_eq!(
        serde_json::from_str::<ResolvedBindings>(&json)?,
        fixture.bindings
    );

    let file = r#"{"orders.csv":"#;
    let adapter = format!(r#"{{"{EXPORT}":"#);
    let egress = r#"[{"host":"data.example","port":443}"#;
    let digest = ContentDigest::of(b"other");
    for (from, to, expected) in [
        (
            file,
            format!(r#"{{"orders.csv":{{"digest":"{digest}","size_bytes":1}},"orders.csv":"#),
            "repeated key",
        ),
        (
            &adapter,
            format!(r#"{{"{EXPORT}":{{"id":"other","digest":"{digest}"}},"{EXPORT}":"#),
            "repeated key",
        ),
        (
            r#"{"summary.csv":"#,
            r#"{"summary.csv":"absent","summary.csv":"#.to_owned(),
            "repeated key",
        ),
        (
            egress,
            format!(r#"{egress},{{"host":"data.example","port":443}}"#),
            "repeated entry",
        ),
        (
            r#"{"env":"#,
            r#"{"extra":1,"env":"#.to_owned(),
            "unknown field `extra`",
        ),
    ] {
        assert_eq!(json.matches(from).count(), 1, "`{from}` is not unique");
        let result = serde_json::from_str::<ResolvedBindings>(&json.replacen(from, &to, 1));
        assert!(
            matches!(&result, Err(error) if error.to_string().contains(expected)),
            "expected `{expected}`, got {result:?}"
        );
    }
    Ok(())
}

/// The fields of a JSON object as a positional list. `fields` must be complete.
fn positional(object: &Value, fields: &[&str]) -> TestResult<Value> {
    let list: Option<Vec<Value>> = fields.iter().map(|f| object.get(f).cloned()).collect();
    let list = list.ok_or_else(missing("field"))?;
    assert_eq!(
        object.as_object().map(serde_json::Map::len),
        Some(list.len()),
        "{object} has fields that are not listed"
    );
    Ok(Value::Array(list))
}

/// Whether a list was refused for being a list, and not for its content.
fn refused_as_list<T>(result: &Result<T, serde_json::Error>) -> bool {
    let expected = "invalid type: sequence, expected an object with named fields";
    matches!(result, Err(error) if error.to_string().contains(expected))
}

/// Decodes `value` from its named form, then once per place with the object at
/// that JSON pointer written as a list of its fields in declaration order.
/// Returns the places where the list was not refused for being a list.
fn places_that_take_a_list<T>(
    value: &T,
    places: &[(&'static str, &[&str])],
) -> TestResult<Vec<&'static str>>
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let named = serde_json::to_value(value)?;
    let decoded: T = serde_json::from_slice(&serde_json::to_vec(&named)?)?;
    assert_eq!(&decoded, value, "the named form must decode");

    let mut accepted = Vec::new();
    for (place, fields) in places {
        let mut json = named.clone();
        let object = json.pointer_mut(place).ok_or_else(missing("place"))?;
        *object = positional(object, fields)?;
        if !refused_as_list(&serde_json::from_slice::<T>(&serde_json::to_vec(&json)?)) {
            accepted.push(*place);
        }
    }
    Ok(accepted)
}

const DRAFT_FIELDS: [&str; 5] = [
    "schema_version",
    "requested_env",
    "nodes",
    "outputs",
    "requested_bounds",
];
const NODE_FIELDS: [&str; 5] = ["id", "operation", "inputs", "args", "depends_on"];
const BOUNDS_FIELDS: [&str; 6] = [
    "wall_time_ms",
    "cpu_time_ms",
    "memory_bytes",
    "output_bytes",
    "max_processes",
    "max_parallel_steps",
];
const ARTIFACT_FIELDS: [&str; 5] = ["id", "version", "digest", "media_type", "size_bytes"];
const OUTPUT_FIELDS: [&str; 3] = ["step", "target", "replace_existing"];
const BINDINGS_FIELDS: [&str; 6] = ["env", "worker", "adapters", "files", "outputs", "network"];

#[test]
fn plan_structs_decode_from_named_fields_only() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.set_input("table", "source", ValueRef::Artifact(stored_artifact()?))?;
    fixture.node("paid")?.depends_on.insert(id("table")?);
    // Written only when set.
    fixture.draft.outputs[0].replace_existing = true;
    let accepted = places_that_take_a_list(
        &fixture.draft,
        &[
            ("", &DRAFT_FIELDS),
            ("/nodes/1", &NODE_FIELDS),
            ("/outputs/0", &OUTPUT_FIELDS),
            ("/requested_bounds", &BOUNDS_FIELDS),
            ("/nodes/0/inputs/source/artifact", &ARTIFACT_FIELDS),
            ("/nodes/1/args/predicate/expr/eq", &["left", "right"]),
        ],
    )?;
    assert_eq!(accepted, [""; 0]);
    // The version is read first; a list with only a version gets no further.
    assert_decode_error(b"[1]", "expected an object with named fields");
    Ok(())
}

#[test]
fn binding_structs_decode_from_named_fields_only() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.bind_egress([target("data.example", 443)?])?;
    let accepted = places_that_take_a_list(
        &fixture.bindings,
        &[
            ("", &BINDINGS_FIELDS),
            ("/env", &["revision", "manifest"]),
            ("/adapters/dataset.filter@1", &["id", "digest"]),
            ("/files/orders.csv", &["digest", "size_bytes"]),
            ("/network/egress/0", &["host", "port"]),
        ],
    )?;
    assert_eq!(accepted, [""; 0]);
    Ok(())
}

/// Asserts that `decode` takes the named form of `value`, and returns whether
/// it refuses the positional one.
fn refuses_a_list<T: Serialize + PartialEq + std::fmt::Debug>(
    value: &T,
    fields: &[&str],
    decode: fn(Value) -> Result<T, serde_json::Error>,
) -> TestResult<bool> {
    let named = serde_json::to_value(value)?;
    let list = positional(&named, fields)?;
    assert_eq!(&decode(named)?, value, "the named form must decode");
    Ok(refused_as_list(&decode(list)))
}

/// `Type::deserialize` prefers an inherent function over the trait, which
/// generic callers such as `serde_json::from_slice` never see. Each path is
/// therefore written out for its type.
#[test]
fn a_direct_deserialize_call_takes_named_fields_only() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.node("paid")?.depends_on.insert(id("table")?);
    let node = fixture.node("paid")?.clone();
    fixture.draft.outputs[0].replace_existing = true;
    let (draft, bindings) = (&fixture.draft, &fixture.bindings);
    let file = bindings.files.values().next();
    let file = file.ok_or_else(missing("file"))?;
    let bounds = &draft.requested_bounds;

    let refused = [
        (
            "PyPlanDraft",
            refuses_a_list(draft, &DRAFT_FIELDS, PyPlanDraft::deserialize)?,
        ),
        (
            "PyNode",
            refuses_a_list(&node, &NODE_FIELDS, PyNode::deserialize)?,
        ),
        (
            "PlanOutput",
            refuses_a_list(&draft.outputs[0], &OUTPUT_FIELDS, PlanOutput::deserialize)?,
        ),
        (
            "ResourceBounds",
            refuses_a_list(bounds, &BOUNDS_FIELDS, ResourceBounds::deserialize)?,
        ),
        (
            "ArtifactRef",
            refuses_a_list(
                &stored_artifact()?,
                &ARTIFACT_FIELDS,
                ArtifactRef::deserialize,
            )?,
        ),
        (
            "ResolvedBindings",
            refuses_a_list(bindings, &BINDINGS_FIELDS, ResolvedBindings::deserialize)?,
        ),
        (
            "ResolvedEnv",
            refuses_a_list(
                &bindings.env,
                &["revision", "manifest"],
                ResolvedEnv::deserialize,
            )?,
        ),
        (
            "AdapterIdentity",
            refuses_a_list(
                &adapter(LOAD)?,
                &["id", "digest"],
                AdapterIdentity::deserialize,
            )?,
        ),
        (
            "ResolvedFile",
            refuses_a_list(file, &["digest", "size_bytes"], ResolvedFile::deserialize)?,
        ),
        (
            "EgressTarget",
            refuses_a_list(
                &target("data.example", 443)?,
                &["host", "port"],
                EgressTarget::deserialize,
            )?,
        ),
    ];
    let accepted: Vec<&str> = refused
        .iter()
        .filter(|(_, refused)| !refused)
        .map(|(name, _)| *name)
        .collect();
    assert_eq!(accepted, [""; 0], "these types take a positional list");
    Ok(())
}

#[test]
fn a_network_scope_has_one_spelling() -> TestResult {
    let one = r#"{"host":"a.example","port":443}"#;
    let two = r#"{"host":"b.example","port":443}"#;
    let targets = [target("a.example", 443)?, target("b.example", 443)?];
    for (scope, json) in [
        (NetworkScope::Denied, r#""denied""#.to_owned()),
        // Decodes, but `freeze` refuses it.
        (
            NetworkScope::Egress(BTreeSet::new()),
            r#"{"egress":[]}"#.to_owned(),
        ),
        (
            NetworkScope::Egress(targets.into()),
            format!(r#"{{"egress":[{one},{two}]}}"#),
        ),
    ] {
        assert_eq!(serde_json::to_string(&scope)?, json);
        assert_eq!(serde_json::from_str::<NetworkScope>(&json)?, scope);
        let value: Value = serde_json::from_str(&json)?;
        assert_eq!(NetworkScope::deserialize(value)?, scope);
    }

    // Every refused text is still valid JSON, so only the scope can object.
    let mut accepted = Vec::new();
    for json in [
        r#"{"denied":null}"#,
        r#""egress""#,
        r#""allowed""#,
        r#""Denied""#,
        r#"{"allowed":[]}"#,
        r#"{"denied":null,"egress":[]}"#,
        r#"{"egress":[],"denied":null}"#,
        r#"{"egress":[],"zone":1}"#,
        r#"{"egress":[],"egress":[]}"#,
        "{}",
        "[]",
        r#"["denied"]"#,
        "null",
        r#"{"egress":null}"#,
        &format!(r#"{{"egress":[{one},{one}]}}"#),
    ] {
        let value: Value = serde_json::from_str(json)?;
        // A `Value` keeps only one of two equal keys; there is nothing left to
        // refuse in it.
        let repeats_a_key = value.to_string().len() < json.len();
        if serde_json::from_str::<NetworkScope>(json).is_ok()
            || (!repeats_a_key && NetworkScope::deserialize(value).is_ok())
        {
            accepted.push(json.to_owned());
        }
    }
    assert_eq!(accepted, [""; 0], "these spellings must be refused");
    Ok(())
}

#[test]
fn error_messages_do_not_carry_raw_control_characters() {
    // The parser quotes field names; JSON escapes let a document smuggle an
    // ANSI sequence and a bidi override into them.
    let hostile = edited(
        r#""schema_version": 1"#,
        r#""schema_version": 1, "\u001b[2J\u202eevil\n": 1"#,
    );
    assert_decode_error(hostile.as_bytes(), r"\u{001b}[2J\u{202e}evil");
    let message = decode(hostile.as_bytes()).err().map(|e| e.to_string());
    assert!(
        message
            .as_deref()
            .is_some_and(harw_untrusted_text::is_clean),
        "{message:?}"
    );

    let name = "x".repeat(10_000);
    let long = edited(
        r#""schema_version": 1"#,
        &format!(r#""schema_version": 1, "{name}": 1"#),
    );
    assert_decode_error(long.as_bytes(), "unknown field `xxx");
    let message = decode(long.as_bytes()).err().map(|e| e.to_string());
    assert!(message.is_some_and(|text| text.len() < 1_000));
}

// ------------------------------------------------------- names and Unicode

fn name_error<T: FromStr<Err = InvalidId>>(text: &str) -> Option<InvalidId> {
    text.parse::<T>().err()
}

#[test]
fn rejects_malformed_names() {
    type Check = fn(&str) -> Option<InvalidId>;
    let long = "a".repeat(129);
    let table: [(IdKind, Check, &str, &[&str]); 11] = [
        (
            IdKind::Step,
            name_error::<StepId>,
            "load-2_b",
            &["", "Load", "2load", "-load", "lo ad", &long[..65]],
        ),
        (
            IdKind::Parameter,
            name_error::<ArgName>,
            "by_2",
            &["", "By", "_by", "by-2", &long[..65]],
        ),
        (
            IdKind::OperationName,
            name_error::<OperationName>,
            "dataset.filter",
            &[
                "",
                "filter",
                "dataset.",
                ".filter",
                "dataset..filter",
                "Dataset.filter",
            ],
        ),
        (
            IdKind::Operation,
            name_error::<OperationId>,
            "dataset.filter@12",
            &[
                "dataset.filter",
                "dataset.filter@",
                "dataset.filter@0",
                "dataset.filter@01",
                "dataset.filter@+1",
                "dataset.filter@1@1",
                "dataset.filter@4294967296",
            ],
        ),
        (
            IdKind::EnvRevision,
            name_error::<EnvRevisionId>,
            "analysis@rev3",
            &["", "@rev3", "analysis rev3", "../rev3", &long],
        ),
        (
            IdKind::Artifact,
            name_error::<ArtifactId>,
            "a1",
            &["", "a/1", &long],
        ),
        (
            IdKind::Adapter,
            name_error::<AdapterId>,
            "pandas@2.2",
            &["", "pandas:2", &long],
        ),
        (
            IdKind::Plan,
            name_error::<PlanId>,
            "plan-1",
            &["", "plan 1", &long],
        ),
        (
            IdKind::MediaType,
            name_error::<MediaType>,
            "text/csv",
            &[
                "",
                "text",
                "text/",
                "/csv",
                "Text/csv",
                "text/csv; a=b",
                "a/b/c",
            ],
        ),
        (
            IdKind::LiveObject,
            name_error::<LiveObjectId>,
            "obj.1",
            &["", "obj 1", &long],
        ),
        (
            IdKind::Host,
            name_error::<HostName>,
            "data.example",
            &[
                "",
                "Data.example",
                "-data.example",
                "data..example",
                "data.example:443",
                "127.0.0.1",
                "2130706433",
                "[::1]",
            ],
        ),
    ];
    for (kind, check, valid, invalid) in table {
        assert_eq!(check(valid), None, "{valid}");
        for text in invalid {
            assert_eq!(check(text), malformed(kind), "{kind}: `{text}`");
        }
    }
}

#[test]
fn rejects_path_traversal_variants() {
    for valid in ["orders.csv", "in/orders.csv", ".hidden", "..a", "a..b"] {
        assert_eq!(name_error::<FileRef>(valid), None, "{valid}");
    }
    let long_component = "a".repeat(256);
    let long_path = "a/".repeat(512) + "a";
    for invalid in [
        "",
        ".",
        "..",
        "/orders.csv",
        "//host/orders.csv",
        "../orders.csv",
        "in/../orders.csv",
        "in/..",
        "./orders.csv",
        "in/./orders.csv",
        "in//orders.csv",
        "in/",
        "..\\orders.csv",
        "in\\orders.csv",
        "C:orders.csv",
        "C:/orders.csv",
        &long_component,
        &long_path,
    ] {
        assert_eq!(
            name_error::<FileRef>(invalid),
            malformed(IdKind::File),
            "`{invalid}`"
        );
        let wire = format!(r#"{{"file": {invalid:?}}}"#);
        assert_decode_error(
            edited(r#"{"file": "orders.csv"}"#, &wire).as_bytes(),
            "invalid workspace-relative file path",
        );
    }
}

#[test]
fn rejects_invisible_characters_in_names() {
    // Visible Unicode is fine; it is compared byte for byte.
    assert_eq!(name_error::<ColumnName>("Größe – ☃"), None);
    assert_eq!(name_error::<FileRef>("Übersicht ☃.csv"), None);
    assert_eq!(name_error::<FileRef>("two words.csv"), None);
    for spaced in [" a.csv", "a.csv ", "in /a.csv", "in/\u{a0}a.csv"] {
        assert_eq!(
            name_error::<FileRef>(spaced),
            malformed(IdKind::File),
            "{spaced:?}"
        );
    }
    for ch in [
        '\0', '\n', '\u{1b}', '\u{200b}', '\u{202e}', '\u{feff}', '\u{034f}', '\u{115f}',
        '\u{1160}', '\u{17b4}', '\u{17b5}', '\u{180b}', '\u{180f}', '\u{3164}', '\u{ffa0}',
    ] {
        let name = format!("sta{ch}tus");
        assert_eq!(
            name_error::<ColumnName>(&name),
            malformed(IdKind::Column),
            "{ch:?}"
        );
        assert_eq!(
            name_error::<FileRef>(&name),
            malformed(IdKind::File),
            "{ch:?}"
        );
        let escaped = format!(r#"{{"column": "sta\u{:04x}tus"}}"#, u32::from(ch));
        assert_decode_error(
            edited(r#"{"column": "status"}"#, &escaped).as_bytes(),
            "invalid column name",
        );
    }
    assert_eq!(name_error::<ColumnName>(""), malformed(IdKind::Column));
    assert_eq!(name_error::<ColumnName>(&"a".repeat(256)), None);
    assert_eq!(
        name_error::<ColumnName>(&"a".repeat(257)),
        malformed(IdKind::Column)
    );
}

#[test]
fn rejects_text_that_is_not_unicode() {
    let paid = r#"{"text": "paid"}"#;
    // Counter-check: the pair of surrogates is one valid character.
    assert_eq!(
        decode(edited(paid, r#"{"text": "\ud83d\ude00"}"#).as_bytes()).err(),
        None
    );
    for lone in [r#"{"text": "\ud83d"}"#, r#"{"text": "\ude00"}"#] {
        assert_decode_error(edited(paid, lone).as_bytes(), "hex escape");
    }
    let mut bytes = CSV_PLAN.as_bytes().to_vec();
    if let Some(at) = CSV_PLAN.find(paid) {
        bytes[at + r#"{"text": ""#.len()] = 0xff;
    }
    assert_decode_error(&bytes, "unicode");
}

// ---------------------------------------------------------------- numbers

#[test]
fn rejects_non_finite_and_malformed_floats() {
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_eq!(FiniteF64::new(value), Err(PyError::InvalidNumber));
    }
    let longest = format!("0.{}", "1".repeat(MAX_FLOAT_TEXT - 2));
    let too_long = format!("{longest}1");
    for valid in ["0.1", "-2.5e-3", "1E+2", &longest] {
        assert_eq!(valid.parse::<FiniteF64>().err(), None, "{valid}");
    }
    for invalid in [
        "",
        "nan",
        "NaN",
        "inf",
        "-Infinity",
        "1e999",
        "-1e999",
        " 1",
        "1_0",
        "0x1",
        "1,5",
        "e",
        &too_long,
    ] {
        assert_eq!(
            invalid.parse::<FiniteF64>(),
            Err(PyError::InvalidNumber),
            "`{invalid}`"
        );
        let wire = format!(r#"{{"float": "{invalid}"}}"#);
        assert_decode_error(
            edited(r#"{"text": "paid"}"#, &wire).as_bytes(),
            "finite decimal text",
        );
    }
    // A JSON number is refused, because it may be read back one bit off.
    assert_decode_error(
        edited(r#"{"text": "paid"}"#, r#"{"float": 0.1}"#).as_bytes(),
        "expected a string",
    );
}

/// Digest of the baseline that compares with `literal` instead of `"paid"`.
fn digest_with(literal: Literal) -> TestResult<String> {
    let mut fixture = Fixture::new()?;
    fixture.set_predicate(eq(column("status")?, Expr::Literal(literal)))?;
    Ok(fixture.freeze()?.digest().to_string())
}

#[test]
fn hard_decimals_are_equal_on_the_wire_and_in_rust() -> TestResult {
    for (decimal, value) in [
        ("0.1", 0.1),
        ("0.30000000000000004", 0.1 + 0.2),
        ("123456789.12345679", 123_456_789.123_456_79),
        ("9007199254740993", 9_007_199_254_740_992.0),
        ("1.7976931348623157e308", f64::MAX),
        ("2.2250738585072014e-308", f64::MIN_POSITIVE),
        ("5e-324", f64::from_bits(1)),
    ] {
        let wire = edited(
            r#"{"text": "paid"}"#,
            &format!(r#"{{"float": "{decimal}"}}"#),
        );
        let mut fixture = Fixture::new()?;
        fixture.draft = decode(wire.as_bytes())?;
        let from_wire = fixture.freeze()?.digest().to_string();
        assert_eq!(from_wire, digest_with(float(value)?)?, "{decimal}");
        // What is stored reads back to the same bits.
        assert_eq!(decode(&serde_json::to_vec(&fixture.draft)?)?, fixture.draft);
        // Counter-check: the next representable number is a different plan.
        let neighbour = f64::from_bits(value.to_bits() - 1);
        assert_ne!(from_wire, digest_with(float(neighbour)?)?, "{decimal}");
    }
    Ok(())
}

#[test]
fn negative_zero_is_zero() -> TestResult {
    let zero = FiniteF64::new(0.0)?;
    for negative in [FiniteF64::new(-0.0)?, "-0.0".parse()?, "-0e5".parse()?] {
        assert_eq!(negative.get().to_bits(), 0);
        assert_eq!(negative, zero);
        assert_eq!(negative.to_string(), zero.to_string());
        assert_eq!(
            digest_with(Literal::Float(negative))?,
            digest_with(Literal::Float(zero))?
        );
    }
    Ok(())
}

// ---------------------------------------------------- operations and types

#[test]
fn rejects_unknown_operation_and_version() -> TestResult {
    for unknown in ["dataset.pivot@1", "dataset.filter@2"] {
        assert_eq!(
            refusal(|f| {
                f.node("paid")?.operation = id(unknown)?;
                Ok(())
            })?,
            Some(PyError::UnknownOperation {
                step: id("paid")?,
                operation: id(unknown)?,
            })
        );
    }
    Ok(())
}

#[test]
fn rejects_duplicate_step_missing_input_cycle_and_bad_types() -> TestResult {
    // Duplicate step.
    assert_eq!(
        refusal(|f| {
            let copy = f.node("paid")?.clone();
            f.draft.nodes.push(copy);
            Ok(())
        })?,
        Some(PyError::DuplicateStep { step: id("paid")? })
    );

    // Missing step, through data and through an explicit dependency.
    let dangling = Some(PyError::MissingStep {
        step: id("paid")?,
        missing: id("ghost")?,
    });
    assert_eq!(
        refusal(|f| f.set_input("paid", "data", step_ref("ghost")?))?,
        dangling
    );
    assert_eq!(
        refusal(|f| {
            f.node("paid")?.depends_on.insert(id("ghost")?);
            Ok(())
        })?,
        dangling
    );

    // Cycles: a step on itself, and one around three steps.
    assert_eq!(
        refusal(|f| {
            f.node("paid")?.depends_on.insert(id("paid")?);
            Ok(())
        })?
        .map(|error| matches!(error, PyError::Cycle { .. })),
        Some(true)
    );
    let around = refusal(|f| {
        f.node("paid")?.depends_on.insert(id("summary")?);
        Ok(())
    })?;
    assert!(
        matches!(&around, Some(PyError::Cycle { step })
            if ["paid", "totals", "summary"].contains(&step.as_str())),
        "{around:?}"
    );

    // An input of the wrong type: a file, a constant, a dataset, an artifact.
    let bad_input = |step: &str, name: &str| -> TestResult<Option<PyError>> {
        Ok(Some(PyError::TypeMismatch {
            step: id(step)?,
            name: id(name)?,
        }))
    };
    for value in [
        ValueRef::File(id("orders.csv")?),
        ValueRef::Literal(text("table")),
        ValueRef::Artifact(stored_artifact()?),
    ] {
        assert_eq!(
            refusal(|f| f.set_input("paid", "data", value))?,
            bad_input("paid", "data")?
        );
    }
    assert_eq!(
        refusal(|f| {
            f.add_export("copy", "paid", "copy.csv")?;
            f.set_input("totals", "data", step_ref("copy")?)
        })?,
        bad_input("totals", "data")?
    );
    Ok(())
}

#[test]
fn rejects_missing_and_unknown_parameters() -> TestResult {
    let step: StepId = id("totals")?;
    let by: ArgName = id("by")?;
    assert_eq!(
        refusal(|f| {
            f.node("totals")?.inputs.clear();
            Ok(())
        })?,
        Some(PyError::MissingParameter {
            step: step.clone(),
            name: id("data")?,
        })
    );
    assert_eq!(
        refusal(|f| {
            f.node("totals")?.args.remove(&by);
            Ok(())
        })?,
        Some(PyError::MissingParameter {
            step: step.clone(),
            name: by,
        })
    );
    let unknown = Some(PyError::UnknownParameter {
        step,
        name: id("extra")?,
    });
    assert_eq!(
        refusal(|f| f.set_input("totals", "extra", step_ref("paid")?))?,
        unknown
    );
    assert_eq!(
        refusal(|f| f.set_arg("totals", "extra", ArgValue::Literal(Literal::Bool(true))))?,
        unknown
    );
    Ok(())
}

#[test]
fn rejects_arguments_of_the_wrong_type() -> TestResult {
    for (name, value) in [
        ("by", ArgValue::Column(id("customer")?)),
        ("by", columns(&[])?),
        ("by", columns(&["customer", "customer"])?),
        ("value", columns(&["amount"])?),
        ("value", ArgValue::Literal(text("amount"))),
        ("value", ArgValue::Expr(column("amount")?)),
    ] {
        assert_eq!(
            refusal(|f| f.set_arg("totals", name, value))?,
            Some(PyError::TypeMismatch {
                step: id("totals")?,
                name: id(name)?,
            })
        );
    }

    // Constants are never converted: an integer is not a float.
    let probe = |value: Literal| {
        refusal(|f| {
            let ty = ArgType::Scalar(ScalarType::Float);
            f.add_probe(ty, [], [("low", ArgValue::Literal(value))])
        })
    };
    assert_eq!(probe(float(1.0)?)?, None);
    for value in [Literal::Int(1), text("1.0"), Literal::Bool(true)] {
        assert_eq!(
            probe(value)?,
            Some(PyError::TypeMismatch {
                step: id("probe")?,
                name: id("low")?,
            })
        );
    }
    Ok(())
}

#[test]
fn refuses_live_references() -> TestResult {
    let live = r#"{"live": "frame-1"}"#;
    let wire = edited(r#"{"file": "orders.csv"}"#, live);
    // It decodes, and only validation refuses it.
    let draft = decode(wire.as_bytes())?;
    assert_eq!(
        refusal(|f| {
            f.draft = draft;
            Ok(())
        })?,
        Some(PyError::LiveObjectRefused { step: id("table")? })
    );
    Ok(())
}

// -------------------------------------------------------- typed arguments

const VALUE_NAME: &str = "low";

fn probe_node() -> TestResult<PyNode> {
    Ok(PyNode::new(id("probe")?, id(PROBE)?))
}

/// Writes `value` through [`PlanArg`], stores the step as JSON and reads the
/// value back.
fn assert_round_trip<T>(value: T, ty: ArgType, stored: ArgValue) -> TestResult
where
    T: PlanArg + Clone + PartialEq + std::fmt::Debug,
{
    assert_eq!(T::TYPE, ty);
    let name = id(VALUE_NAME)?;
    let node = probe_node()?.with_arg(id(VALUE_NAME)?, value.clone())?;
    assert_eq!(node.args.get(&name), Some(&stored));
    let reloaded: PyNode = serde_json::from_str(&serde_json::to_string(&node)?)?;
    assert_eq!(reloaded.arg::<T>(&name), Ok(Some(value)));
    Ok(())
}

#[test]
fn typed_arguments_round_trip() -> TestResult {
    let number = FiniteF64::new(0.1)?;
    let amount: ColumnName = id("amount")?;
    let names = vec![id("region")?, id("customer")?];
    let condition = nested(3)?;
    let scalar = ArgType::Scalar;
    let literal = ArgValue::Literal;

    assert_round_trip(true, scalar(ScalarType::Bool), literal(Literal::Bool(true)))?;
    assert_round_trip(
        i64::MIN,
        scalar(ScalarType::Int),
        literal(Literal::Int(i64::MIN)),
    )?;
    assert_round_trip(
        number,
        scalar(ScalarType::Float),
        literal(Literal::Float(number)),
    )?;
    assert_round_trip(
        "paid".to_owned(),
        scalar(ScalarType::Text),
        literal(text("paid")),
    )?;
    assert_round_trip(amount.clone(), ArgType::Column, ArgValue::Column(amount))?;
    assert_round_trip(names.clone(), ArgType::Columns, ArgValue::Columns(names))?;
    assert_round_trip(
        condition.clone(),
        ArgType::Predicate,
        ArgValue::Expr(condition),
    )
}

/// Which of `values` can be read as `T`, and which of them [`validate`]
/// accepts for an argument declared as `T::TYPE`.
fn accepted_as<T: PlanArg>(values: &[ArgValue]) -> TestResult<[Vec<bool>; 2]> {
    let name: ArgName = id(VALUE_NAME)?;
    let mismatch = PyError::TypeMismatch {
        step: id("probe")?,
        name: name.clone(),
    };
    let accepted = |error: Option<PyError>| match error {
        None => Ok(true),
        Some(error) if error == mismatch => Ok(false),
        Some(error) => Err(TestError::Plan(error)),
    };
    let (mut read, mut validated) = (Vec::new(), Vec::new());
    for value in values {
        let mut node = probe_node()?;
        node.args.insert(name.clone(), value.clone());
        read.push(accepted(node.arg::<T>(&name).err())?);
        let error = refusal(|f| f.add_probe(T::TYPE, [], [(VALUE_NAME, value.clone())]))?;
        validated.push(accepted(error)?);
    }
    Ok([read, validated])
}

#[test]
fn typed_arguments_accept_only_their_own_type() -> TestResult {
    // The values look alike on purpose; nothing may be converted.
    let values = [
        true.into_arg(),
        1_i64.into_arg(),
        FiniteF64::new(1.0)?.into_arg(),
        "a".to_owned().into_arg(),
        id::<ColumnName>("a")?.into_arg(),
        vec![id::<ColumnName>("a")?].into_arg(),
        is_null("a")?.into_arg(),
    ];
    let found = [
        accepted_as::<bool>(&values)?,
        accepted_as::<i64>(&values)?,
        accepted_as::<FiniteF64>(&values)?,
        accepted_as::<String>(&values)?,
        accepted_as::<ColumnName>(&values)?,
        accepted_as::<Vec<ColumnName>>(&values)?,
        accepted_as::<Expr>(&values)?,
    ];
    for (row, [read, validated]) in found.iter().enumerate() {
        let own: Vec<bool> = (0..values.len()).map(|column| column == row).collect();
        assert_eq!(
            validated, &own,
            "validated as the type of {:?}",
            values[row]
        );
        assert_eq!(read, &own, "read as the type of {:?}", values[row]);
    }
    Ok(())
}

#[test]
fn an_absent_argument_reads_as_none() -> TestResult {
    let node = probe_node()?.with_arg(id("low")?, 7_i64)?;
    assert_eq!(node.arg::<i64>(&id("high")?), Ok(None));
    assert_eq!(node.arg::<Expr>(&id("high")?), Ok(None));
    // Counter-check: an argument of another type is an error, not absent.
    assert_eq!(node.arg::<i64>(&id("low")?), Ok(Some(7)));
    assert_eq!(
        node.arg::<Expr>(&id("low")?),
        Err(PyError::TypeMismatch {
            step: id("probe")?,
            name: id("low")?,
        })
    );
    Ok(())
}

#[test]
fn a_step_refuses_an_input_that_is_set_twice() -> TestResult {
    let (first, second): (ArgName, ArgName) = (id("first")?, id("second")?);
    let node = probe_node()?.with_input(first.clone(), step_ref("table")?)?;
    let both = node.clone().with_input(second, step_ref("paid")?)?;
    assert_eq!(both.inputs.len(), 2);
    // Another value and even the same value.
    for again in ["paid", "table"] {
        assert_eq!(
            node.clone().with_input(first.clone(), step_ref(again)?),
            Err(PyError::DuplicateParameter {
                step: id("probe")?,
                name: first.clone(),
            })
        );
    }
    Ok(())
}

#[test]
fn a_step_refuses_an_argument_that_is_set_twice() -> TestResult {
    let (low, high): (ArgName, ArgName) = (id("low")?, id("high")?);
    let node = probe_node()?.with_arg(low.clone(), 1_i64)?;
    let both = node.clone().with_arg(high, 2_i64)?;
    assert_eq!(both.args.len(), 2);
    let refused = Err(PyError::DuplicateParameter {
        step: id("probe")?,
        name: low.clone(),
    });
    // Another value, the same value and another type.
    assert_eq!(node.clone().with_arg(low.clone(), 2_i64), refused);
    assert_eq!(node.clone().with_arg(low.clone(), 1_i64), refused);
    assert_eq!(node.with_arg(low, true), refused);
    Ok(())
}

// ------------------------------------------------------------ expressions

#[test]
fn rejects_expressions_that_are_not_conditions() -> TestResult {
    let null = || is_null("status");
    let valid = eq(column("status")?, Expr::Literal(text("paid")));
    for accepted in [
        null()?,
        eq(column("status")?, column("previous")?),
        Expr::And(vec![valid.clone(), null()?]),
        Expr::Or(vec![valid.clone(), Expr::And(vec![null()?, null()?])]),
    ] {
        assert_eq!(refusal(|f| f.set_predicate(accepted))?, None);
    }

    let not_a_condition = "a column or a literal is not a condition; compare it";
    let too_few = "`and` and `or` need at least two conditions";
    let not_an_operand = "a comparison takes a column or a literal on each side";
    for (expr, reason) in [
        (column("status")?, not_a_condition),
        (Expr::Literal(Literal::Bool(true)), not_a_condition),
        (
            Expr::And(vec![valid.clone(), column("status")?]),
            not_a_condition,
        ),
        (Expr::And(vec![]), too_few),
        (Expr::And(vec![valid.clone()]), too_few),
        (Expr::Or(vec![valid.clone()]), too_few),
        (eq(valid.clone(), column("status")?), not_an_operand),
        (eq(column("status")?, null()?), not_an_operand),
    ] {
        assert_eq!(
            refusal(|f| f.set_predicate(expr))?,
            Some(PyError::InvalidExpression {
                step: id("paid")?,
                name: id("predicate")?,
                reason,
            })
        );
    }
    Ok(())
}

/// A valid predicate with exactly `depth` levels.
fn nested(depth: u32) -> TestResult<Expr> {
    let mut expr = is_null("status")?;
    for _ in 1..depth {
        expr = Expr::And(vec![is_null("status")?, expr]);
    }
    Ok(expr)
}

#[test]
fn expression_depth_has_a_hard_maximum() -> TestResult {
    let with_limit = |limit: u32, depth: u32| {
        refusal(|f| {
            f.bounds.graph.max_expression_depth = limit;
            f.set_predicate(nested(depth)?)
        })
    };
    let refused = |limit: u32| {
        Some(PyError::LimitExceeded {
            what: "expression depth",
            limit: limit.into(),
        })
    };
    assert_eq!(with_limit(16, 16)?, None);
    assert_eq!(with_limit(16, 17)?, refused(16));
    // A host cannot configure more than the hard maximum.
    assert_eq!(with_limit(u32::MAX, MAX_EXPRESSION_DEPTH)?, None);
    assert_eq!(
        with_limit(u32::MAX, MAX_EXPRESSION_DEPTH + 1)?,
        refused(MAX_EXPRESSION_DEPTH)
    );
    Ok(())
}

// ----------------------------------------------------------------- limits

#[test]
fn rejects_unbounded_graph() -> TestResult {
    type Limit = fn(&mut GraphBounds) -> &mut u32;
    // The exact use of the baseline, extended by one explicit dependency so
    // that `totals` waits for two steps and two steps wait for `table`.
    let table: [(&'static str, Limit, u32); 8] = [
        ("steps", |g| &mut g.max_steps, 4),
        ("outputs", |g| &mut g.max_outputs, 1),
        ("inputs of one step", |g| &mut g.max_fan_in, 2),
        ("users of one step", |g| &mut g.max_fan_out, 2),
        ("steps on one path", |g| &mut g.max_depth, 4),
        // `totals`: "paid" + "customer" + "amount".
        (
            "argument bytes of one step",
            |g| &mut g.max_arg_bytes,
            4 + 8 + 6,
        ),
        ("expression nodes", |g| &mut g.max_expression_nodes, 3),
        ("expression depth", |g| &mut g.max_expression_depth, 2),
    ];
    for (what, limit, used) in table {
        let with_limit = |value: u32| {
            refusal(|f| {
                f.node("totals")?.depends_on.insert(id("table")?);
                *limit(&mut f.bounds.graph) = value;
                Ok(())
            })
        };
        assert_eq!(with_limit(used)?, None, "{what} at the limit");
        assert_eq!(
            with_limit(used - 1)?,
            Some(PyError::LimitExceeded {
                what,
                limit: u64::from(used) - 1,
            }),
            "{what} above the limit"
        );
    }

    assert_eq!(
        refusal(|f| {
            f.draft.nodes.clear();
            f.draft.outputs.clear();
            Ok(())
        })?,
        Some(PyError::EmptyPlan)
    );
    Ok(())
}

#[test]
fn fan_in_counts_distinct_steps() -> TestResult {
    assert_eq!(
        refusal(|f| {
            f.bounds.graph.max_fan_in = 1;
            f.bounds.graph.max_fan_out = 1;
            f.node("totals")?.depends_on.insert(id("paid")?);
            Ok(())
        })?,
        None
    );
    Ok(())
}

#[test]
fn draft_length_is_checked_before_parsing() -> TestResult {
    let length = u32::try_from(CSV_PLAN.len()).map_err(ctx("length"))?;
    let with_limit = |bytes: &[u8], max_draft_bytes: u32| {
        let bounds = GraphBounds {
            max_draft_bytes,
            ..GraphBounds::STANDARD
        };
        decode_draft(bytes, &bounds).err()
    };
    let refused = Some(PyError::LimitExceeded {
        what: "draft bytes",
        limit: u64::from(length) - 1,
    });
    assert_eq!(with_limit(CSV_PLAN.as_bytes(), length), None);
    assert_eq!(with_limit(CSV_PLAN.as_bytes(), length - 1), refused);
    // Not JSON at all, but still reported as too long.
    assert_eq!(with_limit(&vec![b'x'; CSV_PLAN.len()], length - 1), refused);
    Ok(())
}

/// Whatever validation accepts can be stored and decoded under the same limits.
#[test]
fn a_draft_at_the_size_limit_reloads_and_one_byte_more_is_refused() -> TestResult {
    // Control characters and quotes are longer in JSON than in memory.
    for constant in ["paid", "\u{1}\"\\\n", "Größe ☃ 😀"] {
        let mut fixture = Fixture::new()?;
        fixture.set_predicate(eq(column("status")?, Expr::Literal(text(constant))))?;
        let length = serde_json::to_vec(&fixture.draft)?.len();
        let length = u32::try_from(length).map_err(ctx("length"))?;

        fixture.bounds.graph.max_draft_bytes = length;
        let digest = fixture.freeze()?.digest();
        assert_eq!(reload(&fixture)?.ensure_digest(&digest), Ok(()));

        fixture.bounds.graph.max_draft_bytes = length - 1;
        assert_eq!(
            fixture.check().err(),
            Some(PyError::LimitExceeded {
                what: "draft bytes",
                limit: u64::from(length) - 1,
            }),
            "{constant:?}"
        );
    }
    Ok(())
}

/// Raises one resource by one and returns the new value.
type Raise = fn(&mut ResourceBounds) -> u64;

fn raise64(value: &mut NonZeroU64) -> u64 {
    *value = value.saturating_add(1);
    value.get()
}

fn raise32(value: &mut NonZeroU32) -> u64 {
    *value = value.saturating_add(1);
    value.get().into()
}

const RESOURCES: [(&str, Raise); 6] = [
    ("wall time", |r| raise64(&mut r.wall_time_ms)),
    ("cpu time", |r| raise64(&mut r.cpu_time_ms)),
    ("memory", |r| raise64(&mut r.memory_bytes)),
    ("output size", |r| raise64(&mut r.output_bytes)),
    ("number of processes", |r| raise32(&mut r.max_processes)),
    ("number of parallel steps", |r| {
        raise32(&mut r.max_parallel_steps)
    }),
];

#[test]
fn rejects_resources_above_the_host_maximum() -> TestResult {
    // The baseline requests exactly the maximum, so one more is too much.
    for (what, raise) in RESOURCES {
        let mut requested = 0;
        let error = refusal(|f| {
            requested = raise(&mut f.draft.requested_bounds);
            Ok(())
        })?;
        assert_eq!(
            error,
            Some(PyError::ResourceExceeded {
                what,
                requested,
                allowed: requested - 1,
            })
        );
    }
    Ok(())
}

// -------------------------------------------------------- stored artifacts

/// The baseline that loads `table` from an artifact and reads others in a
/// second step.
fn with_artifacts(table: &ArtifactRef, probe: &[&ArtifactRef]) -> TestResult<Fixture> {
    let mut fixture = Fixture::new()?;
    fixture.bindings.files.clear();
    fixture.set_input("table", "source", ValueRef::Artifact(table.clone()))?;
    let inputs = ["first", "second"].into_iter().zip(probe);
    fixture.add_probe(
        ArgType::Column,
        inputs.map(|(name, artifact)| (name, ValueRef::Artifact((*artifact).clone()))),
        [],
    )?;
    Ok(fixture)
}

#[test]
fn requested_artifacts_lists_every_claim_once() -> TestResult {
    let none = Fixture::new()?.check()?;
    assert_eq!(none.requested_artifacts(), &BTreeSet::new());

    let artifact = stored_artifact()?;
    // Other content is no contradiction for another id or another version.
    let other_id = ArtifactRef {
        id: id("orders-2027")?,
        digest: ContentDigest::of(b"other"),
        ..artifact.clone()
    };
    let other_version = ArtifactRef {
        version: nz32(2)?,
        size_bytes: 9,
        ..artifact.clone()
    };
    for (probe, expected) in [
        (vec![&artifact, &artifact], vec![&artifact]),
        (
            vec![&other_id, &other_version],
            vec![&artifact, &other_id, &other_version],
        ),
    ] {
        let frozen = with_artifacts(&artifact, &probe)?.freeze()?;
        let expected: BTreeSet<_> = expected.into_iter().cloned().collect();
        assert_eq!(frozen.checked().requested_artifacts(), &expected);
        assert_eq!(frozen.checked().requested_files(), &BTreeSet::new());
    }
    Ok(())
}

#[test]
fn rejects_contradicting_claims_for_one_artifact_version() -> TestResult {
    let artifact = stored_artifact()?;
    let conflict = |step: &str| -> TestResult<Option<PyError>> {
        Ok(Some(PyError::ArtifactConflict {
            step: id(step)?,
            artifact: id("orders-2026")?,
        }))
    };
    let same = with_artifacts(&artifact, &[&artifact, &artifact])?;
    assert_eq!(same.freeze().err(), None);
    for other in [
        ArtifactRef {
            digest: ContentDigest::of(b"other"),
            ..artifact.clone()
        },
        ArtifactRef {
            media_type: id("text/plain")?,
            ..artifact.clone()
        },
        ArtifactRef {
            size_bytes: 9,
            ..artifact.clone()
        },
    ] {
        // In two steps; the later one in the list is named.
        let mut fixture = with_artifacts(&artifact, &[&other])?;
        assert_eq!(fixture.check().err(), conflict("probe")?);
        fixture.draft.nodes.reverse();
        assert_eq!(fixture.check().err(), conflict("table")?);

        // In two inputs of one step.
        let mut fixture = Fixture::new()?;
        let inputs = [
            ("first", ValueRef::Artifact(artifact.clone())),
            ("second", ValueRef::Artifact(other)),
        ];
        fixture.add_probe(ArgType::Column, inputs, [])?;
        assert_eq!(fixture.check().err(), conflict("probe")?);
    }
    Ok(())
}

// ---------------------------------------------------------------- outputs

#[test]
fn rejects_duplicate_output_and_invalid_path() -> TestResult {
    let second = |target: &'static str| refusal(|f| f.add_export("copy", "paid", target));
    let conflict = |target: &str| -> TestResult<Option<PyError>> {
        Ok(Some(PyError::OutputConflict {
            target: id(target)?,
        }))
    };
    assert_eq!(second("copy.csv")?, None);
    // The path of another output, of an input, and a path below a file.
    for taken in ["summary.csv", "orders.csv", "summary.csv/part.csv"] {
        assert_eq!(second(taken)?, conflict(taken)?);
    }

    assert_eq!(
        refusal(|f| {
            f.draft.outputs.push(output("summary", "again.csv")?);
            Ok(())
        })?,
        Some(PyError::DuplicateOutputStep {
            step: id("summary")?,
        })
    );
    for path in ["../summary.csv", "/summary.csv"] {
        assert_decode_error(
            edited(r#""summary.csv""#, &format!("{path:?}")).as_bytes(),
            "invalid workspace-relative file path",
        );
    }
    Ok(())
}

#[test]
fn output_paths_that_differ_only_in_case_collide() -> TestResult {
    // Some file systems ignore case; the answer must not depend on them.
    for taken in ["Summary.CSV", "ORDERS.csv"] {
        assert_eq!(
            refusal(|f| f.add_export("copy", "paid", taken))?,
            Some(PyError::OutputConflict { target: id(taken)? })
        );
    }
    Ok(())
}

/// The refusal of a plan with these two output paths.
fn two_outputs(first: &str, second: &str) -> TestResult<Option<PyError>> {
    refusal(|f| {
        f.retarget(first)?;
        f.add_export("copy", "paid", second)
    })
}

fn assert_paths_collide(one: &str, other: &str) -> TestResult {
    for (first, second) in [(one, other), (other, one)] {
        assert_eq!(
            two_outputs(first, second)?,
            Some(PyError::OutputConflict {
                target: id(second)?,
            }),
            "`{first}` and `{second}`"
        );
    }
    Ok(())
}

#[test]
fn output_path_case_does_not_depend_on_the_context() -> TestResult {
    for (one, other) in [
        // The last letter is a final sigma in one spelling only.
        ("οδος.csv", "ΟΔΟΣ.csv"),
        ("οδοσ.csv", "οδος.csv"),
        ("ſ.csv", "s.csv"),
        ("ſ.csv", "S.csv"),
        ("\u{212a}.csv", "k.csv"),
        ("οδος", "ΟΔΟΣ/part.csv"),
    ] {
        assert_paths_collide(one, other)?;
    }
    // Counter-check: other letters, also with the same base letter.
    for (one, other) in [("οδος.csv", "οδον.csv"), ("ś.csv", "s.csv")] {
        assert_eq!(two_outputs(one, other)?, None);
    }
    Ok(())
}

/// `ẞ` (U+1E9E) is the capital form of `ß`.
#[test]
fn output_paths_with_capital_and_small_sharp_s_collide() -> TestResult {
    assert_eq!("ẞ".to_lowercase(), "ß");
    assert_paths_collide("maẞ.csv", "maß.csv")
}

#[test]
fn rejects_outputs_that_do_not_fit_the_graph() -> TestResult {
    let replaced = |step: &'static str| {
        refusal(|f| {
            f.draft.outputs.push(output(step, "extra.csv")?);
            Ok(())
        })
    };
    assert_eq!(
        replaced("ghost")?,
        Some(PyError::MissingOutputStep { step: id("ghost")? })
    );
    assert_eq!(
        replaced("paid")?,
        Some(PyError::OutputNotArtifact { step: id("paid")? })
    );
    assert_eq!(
        refusal(|f| {
            f.draft.outputs.clear();
            Ok(())
        })?,
        Some(PyError::NoOutputs)
    );
    assert_eq!(
        refusal(|f| {
            f.add_export("copy", "paid", "copy.csv")?;
            f.draft.outputs.pop();
            Ok(())
        })?,
        Some(PyError::UnusedArtifact { step: id("copy")? })
    );
    Ok(())
}

// --------------------------------------------------- contracts and catalog

#[test]
fn rejects_contracts_that_contradict_themselves() -> TestResult {
    type Change = fn(&mut Contract) -> TestResult;
    let table: [(&str, &'static str, Change); 9] = [
        (LOAD, "an input name is repeated", |c| {
            c.inputs.push(c.inputs[0].clone());
            Ok(())
        }),
        (GROUP_SUM, "an argument name is repeated", |c| {
            c.args.push(c.args[0].clone());
            Ok(())
        }),
        // Inputs and arguments share one namespace.
        (GROUP_SUM, "an argument name is repeated", |c| {
            c.args.push(arg("data", ArgType::Column, false)?);
            Ok(())
        }),
        (LOAD, "an input accepts no type", |c| {
            c.inputs.push(input("extra", [], false)?);
            Ok(())
        }),
        (FILTER, "no effect is declared", |c| {
            c.effects.clear();
            Ok(())
        }),
        (
            LOAD,
            "an input accepts a file, but reading files is not declared",
            |c| {
                c.effects = vec![EffectKind::ReadArtifact];
                Ok(())
            },
        ),
        (
            LOAD,
            "an input accepts an artifact or a dataset, but reading artifacts is not declared",
            |c| {
                c.effects = vec![EffectKind::ReadFile];
                Ok(())
            },
        ),
        (
            EXPORT,
            "the output is an artifact, but writing artifacts is not declared",
            |c| {
                c.effects = vec![EffectKind::ReadArtifact];
                Ok(())
            },
        ),
        (
            FILTER,
            "an operation cannot produce a workspace file, only an artifact",
            |c| {
                c.output = ValueType::File;
                Ok(())
            },
        ),
    ];
    for (operation, reason, change) in table {
        assert_eq!(
            refusal(|f| change(f.contract(operation)?))?,
            Some(PyError::InvalidContract {
                operation: id(operation)?,
                reason,
            })
        );
    }
    Ok(())
}

#[test]
fn a_contract_that_accepts_a_dataset_declares_reading_artifacts() -> TestResult {
    use EffectKind::{Network, ReadArtifact, ReadFile, WriteArtifact};
    let with_effects = |effects: &[EffectKind]| {
        refusal(|f| {
            f.contract(FILTER)?.effects = effects.to_vec();
            Ok(())
        })
    };
    assert_eq!(with_effects(&[ReadArtifact])?, None);
    assert_eq!(
        with_effects(&[ReadFile, WriteArtifact, Network])?,
        Some(PyError::InvalidContract {
            operation: id(FILTER)?,
            reason: "an input accepts an artifact or a dataset, but reading artifacts is not declared",
        })
    );
    // An operation that takes no dataset does not have to declare it.
    assert_eq!(
        refusal(|f| {
            let contract = f.contract(LOAD)?;
            contract.inputs[0].accepts = [ValueType::File].into();
            contract.effects = vec![ReadFile];
            Ok(())
        })?,
        None
    );
    Ok(())
}

#[test]
fn rejects_a_catalog_that_answers_with_another_contract() -> TestResult {
    let mut fixture = Fixture::new()?;
    let build = |f: &mut Fixture, operation| Ok::<_, TestError>(f.contract(operation)?.build()?);
    let mut catalog = BTreeMap::new();
    for operation in [LOAD, FILTER, GROUP_SUM, EXPORT] {
        catalog.insert(id(operation)?, build(&mut fixture, operation)?);
    }
    let check = |catalog: &BTreeMap<OperationId, OperationContract>| {
        validate(fixture.draft.clone(), catalog, &fixture.bounds).err()
    };
    assert_eq!(check(&catalog), None);

    // The same contract under another version.
    let mut other = csv_contracts()?;
    other[1].id = id("dataset.filter@2")?;
    catalog.insert(id(FILTER)?, other[1].build()?);
    assert_eq!(
        check(&catalog),
        Some(PyError::CatalogMismatch {
            operation: id(FILTER)?,
        })
    );
    Ok(())
}

#[test]
fn rejects_operations_declared_twice() -> TestResult {
    // Even an equal contract is a duplicate.
    assert_eq!(
        refusal(|f| {
            f.contracts.extend(csv_contracts()?.into_iter().take(1));
            Ok(())
        })?,
        Some(PyError::DuplicateOperation {
            operation: id(LOAD)?,
        })
    );
    Ok(())
}

/// Declares an argument with the type its Rust reader has.
fn typed_arg<T: PlanArg>(name: &str) -> TestResult<ArgSpec> {
    arg(name, T::TYPE, true)
}

/// The four CSV operations as an operation catalog would declare them.
fn declared_catalog() -> TestResult<BTreeMap<OperationId, OperationContract>> {
    use EffectKind::{ReadArtifact, ReadFile, WriteArtifact};
    let operation = |name: &str, inputs, args, output, effects: &[EffectKind]| {
        let effects = EffectTemplate::new(effects.iter().copied());
        let concurrency = ConcurrencyContract::IndependentInputs;
        let contract =
            OperationContract::new(id(name)?, [inputs], args, output, effects, concurrency)?;
        Ok::<_, TestError>(contract)
    };
    let data = || input("data", [ValueType::Dataset], true);
    let source = input("source", [ValueType::File, ValueType::Artifact], true)?;
    let filter = vec![typed_arg::<Expr>("predicate")?];
    let group_sum = vec![
        typed_arg::<Vec<ColumnName>>("by")?,
        typed_arg::<ColumnName>("value")?,
    ];
    let dataset = ValueType::Dataset;
    let export = [ReadArtifact, WriteArtifact];
    Ok(assemble_catalog([
        operation(LOAD, source, vec![], dataset, &[ReadFile, ReadArtifact])?,
        operation(FILTER, data()?, filter, dataset, &[ReadArtifact])?,
        operation(GROUP_SUM, data()?, group_sum, dataset, &[ReadArtifact])?,
        operation(EXPORT, data()?, vec![], ValueType::Artifact, &export)?,
    ])?)
}

#[test]
fn a_declared_catalog_and_typed_steps_give_the_wire_plan() -> TestResult {
    let predicate = eq(column("status")?, Expr::Literal(text("paid")));
    let by: Vec<ColumnName> = vec![id("customer")?];
    let value: ColumnName = id("amount")?;
    let step =
        |name: &str, operation: &str| Ok::<_, TestError>(PyNode::new(id(name)?, id(operation)?));
    let mut fixture = Fixture::new()?;
    fixture.draft.nodes = vec![
        step("table", LOAD)?.with_input(id("source")?, ValueRef::File(id("orders.csv")?))?,
        step("paid", FILTER)?
            .with_input(id("data")?, step_ref("table")?)?
            .with_arg(id("predicate")?, predicate.clone())?,
        step("totals", GROUP_SUM)?
            .with_input(id("data")?, step_ref("paid")?)?
            .with_arg(id("by")?, by.clone())?
            .with_arg(id("value")?, value.clone())?,
        step("summary", EXPORT)?.with_input(id("data")?, step_ref("totals")?)?,
    ];
    let wire = decode(CSV_PLAN.as_bytes())?;
    assert_eq!(fixture.draft, wire);

    let checked = validate(wire, &declared_catalog()?, &fixture.bounds)?;
    let frozen = freeze(checked, fixture.bindings.clone())?;
    assert_eq!(frozen.digest().to_string(), GOLDEN_DIGEST);

    // An operation reads its arguments from the checked plan.
    let nodes = &frozen.checked().draft().nodes;
    assert_eq!(nodes[1].arg(&id("predicate")?), Ok(Some(predicate)));
    assert_eq!(nodes[2].arg(&id("by")?), Ok(Some(by)));
    assert_eq!(nodes[2].arg(&id("value")?), Ok(Some(value)));

    // Counter-check: another constant is another plan.
    let other = decode(edited(r#"{"text": "paid"}"#, r#"{"text": "open"}"#).as_bytes())?;
    assert_ne!(fixture.draft, other);
    Ok(())
}

#[test]
fn adapters_are_found_by_name_and_version() -> TestResult {
    const FILTER_2: &str = "dataset.filter@2";
    let catalog = declared_catalog()?;
    assert!(catalog.contract(&id(FILTER)?).is_some());
    assert_eq!(catalog.contract(&id(FILTER_2)?), None);

    // Both versions in one plan: every step finds the adapter of its own.
    let mut fixture = Fixture::new()?;
    let mut newer = csv_contracts()?.remove(1);
    newer.id = id(FILTER_2)?;
    fixture.contracts.push(newer);
    let mut open = fixture.node("paid")?.clone();
    open.id = id("open")?;
    open.operation = id(FILTER_2)?;
    fixture.draft.nodes.push(open);
    let error = fixture.freeze().err();
    let missing_adapter = |operation: &str| -> TestResult<Option<PyError>> {
        Ok(Some(PyError::MissingAdapter {
            operation: id(operation)?,
        }))
    };
    assert_eq!(error, missing_adapter(FILTER_2)?, "only version 1 is bound");
    let bound = adapter(FILTER_2)?;
    fixture.bindings.adapters.insert(id(FILTER_2)?, bound);
    let frozen = fixture.freeze()?;
    for node in &frozen.checked().draft().nodes {
        assert_eq!(
            frozen.bindings().adapters.get(&node.operation),
            Some(&adapter(&node.operation.to_string())?)
        );
    }

    // The baseline uses version 1 only: version 2 neither replaces it nor may
    // it stand next to it.
    assert_eq!(
        refusal(|f| {
            f.bindings.adapters.remove(&id(FILTER)?);
            f.bindings
                .adapters
                .insert(id(FILTER_2)?, adapter(FILTER_2)?);
            Ok(())
        })?,
        missing_adapter(FILTER)?
    );
    assert_eq!(
        refusal(|f| {
            f.bindings
                .adapters
                .insert(id(FILTER_2)?, adapter(FILTER_2)?);
            Ok(())
        })?,
        Some(PyError::UnexpectedAdapter {
            operation: id(FILTER_2)?,
        })
    );
    Ok(())
}

// --------------------------------------------------------------- bindings

#[test]
fn a_missing_replace_existing_means_false() -> TestResult {
    let draft = decode(CSV_PLAN.as_bytes())?;
    assert!(!draft.outputs[0].replace_existing);
    for replace in [false, true] {
        let to = format!(r#""target": "summary.csv", "replace_existing": {replace}"#);
        let draft = decode(edited(r#""target": "summary.csv""#, &to).as_bytes())?;
        assert_eq!(draft.outputs[0].replace_existing, replace);
        assert_eq!(decode(&serde_json::to_vec(&draft)?)?, draft);
    }
    assert_decode_error(
        edited(
            r#""target": "summary.csv""#,
            r#""target": "summary.csv", "replace_existing": true, "replace_existing": true"#,
        )
        .as_bytes(),
        "duplicate field `replace_existing`",
    );
    Ok(())
}

#[test]
fn freeze_rejects_an_unresolved_or_unexpected_target_state() -> TestResult {
    assert_eq!(
        refusal(|f| {
            f.bindings.outputs.clear();
            Ok(())
        })?,
        Some(PyError::MissingTargetState {
            target: id("summary.csv")?,
        })
    );
    assert_eq!(
        refusal(|f| {
            f.bindings
                .outputs
                .insert(id("other.csv")?, TargetState::Absent);
            Ok(())
        })?,
        Some(PyError::UnexpectedTargetState {
            target: id("other.csv")?,
        })
    );
    Ok(())
}

#[test]
fn freeze_replaces_an_existing_file_only_when_asked() -> TestResult {
    let existing = || {
        TargetState::Existing(ResolvedFile {
            digest: ContentDigest::of(b"old"),
            size_bytes: 3,
        })
    };
    assert_eq!(
        refusal(|f| {
            f.bindings.outputs.insert(id("summary.csv")?, existing());
            Ok(())
        })?,
        Some(PyError::ReplaceNotRequested {
            target: id("summary.csv")?,
        })
    );
    // Permission for one output does not cover another.
    assert_eq!(
        refusal(|f| {
            f.draft.outputs[0].replace_existing = true;
            f.add_export("copy", "paid", "copy.csv")?;
            f.bindings.outputs.insert(id("copy.csv")?, existing());
            Ok(())
        })?,
        Some(PyError::ReplaceNotRequested {
            target: id("copy.csv")?,
        })
    );
    for state in [TargetState::Absent, existing()] {
        assert_eq!(
            refusal(|f| {
                f.draft.outputs[0].replace_existing = true;
                f.bindings.outputs.insert(id("summary.csv")?, state);
                Ok(())
            })?,
            None
        );
    }
    Ok(())
}

#[test]
fn a_target_state_has_one_spelling() -> TestResult {
    let file = format!(
        r#"{{"digest":"{}","size_bytes":3}}"#,
        ContentDigest::of(b"old")
    );
    for json in [
        r#""absent""#.to_owned(),
        format!(r#"{{"existing":{file}}}"#),
    ] {
        let state: TargetState = serde_json::from_str(&json)?;
        assert_eq!(serde_json::to_string(&state)?, json);
    }
    for json in [r#"{"absent":null}"#, r#""existing""#, "{}", "null"] {
        assert!(serde_json::from_str::<TargetState>(json).is_err(), "{json}");
    }
    // A host that does not say is not a host that saw nothing.
    let mut bindings = serde_json::to_value(Fixture::new()?.bindings)?;
    let object = bindings.as_object_mut().ok_or_else(missing("object"))?;
    object.remove("outputs").ok_or_else(missing("outputs"))?;
    let decoded = serde_json::from_slice::<ResolvedBindings>(&serde_json::to_vec(&bindings)?);
    assert!(matches!(&decoded, Err(e) if e.to_string().contains("missing field `outputs`")));
    Ok(())
}

#[test]
fn freeze_rejects_every_binding_that_does_not_fit() -> TestResult {
    assert_eq!(
        refusal(|f| {
            f.bindings.env.revision = id("analysis@rev4")?;
            Ok(())
        })?,
        Some(PyError::EnvironmentMismatch {
            requested: id("analysis@rev3")?,
            resolved: id("analysis@rev4")?,
        })
    );
    assert_eq!(
        refusal(|f| {
            f.bindings.adapters.remove(&id(FILTER)?);
            Ok(())
        })?,
        Some(PyError::MissingAdapter {
            operation: id(FILTER)?,
        })
    );
    assert_eq!(
        refusal(|f| {
            f.bindings.adapters.insert(id(PROBE)?, adapter(PROBE)?);
            Ok(())
        })?,
        Some(PyError::UnexpectedAdapter {
            operation: id(PROBE)?,
        })
    );
    assert_eq!(
        refusal(|f| {
            f.bindings.files.clear();
            Ok(())
        })?,
        Some(PyError::MissingFile {
            file: id("orders.csv")?,
        })
    );
    assert_eq!(
        refusal(|f| {
            let content = f.bindings.files.values().next().cloned();
            let content = content.ok_or_else(missing("file"))?;
            f.bindings.files.insert(id("secrets.csv")?, content);
            Ok(())
        })?,
        Some(PyError::UnexpectedFile {
            file: id("secrets.csv")?,
        })
    );
    Ok(())
}

#[test]
fn freeze_rejects_network_that_is_undeclared_empty_or_unbounded() -> TestResult {
    let many = |count: u32| -> TestResult<Vec<EgressTarget>> {
        (0..count)
            .map(|n| target(&format!("h{n}.example"), 443))
            .collect()
    };
    // Counter-check: declared egress within the limit is accepted.
    let full = many(MAX_EGRESS_TARGETS)?;
    assert_eq!(refusal(|f| f.bind_egress(full))?, None);

    assert_eq!(
        refusal(|f| {
            let targets = BTreeSet::from([target("data.example", 443)?]);
            f.bindings.network = NetworkScope::Egress(targets);
            Ok(())
        })?,
        Some(PyError::UndeclaredNetwork)
    );
    assert_eq!(refusal(|f| f.bind_egress([]))?, Some(PyError::EmptyEgress));
    let too_many = many(MAX_EGRESS_TARGETS + 1)?;
    assert_eq!(
        refusal(|f| f.bind_egress(too_many))?,
        Some(PyError::LimitExceeded {
            what: "egress targets",
            limit: MAX_EGRESS_TARGETS.into(),
        })
    );
    Ok(())
}

// ------------------------------------------------------- order and digest

#[test]
fn execution_order_ignores_the_list_order() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.add_export("archive", "table", "archive.csv")?;
    // `archive` and `paid` could swap after `table`; the smaller id wins.
    let expected = ["table", "archive", "paid", "totals", "summary"];
    for _ in 0..2 {
        for _ in 0..fixture.draft.nodes.len() {
            fixture.draft.nodes.rotate_left(1);
            assert_eq!(fixture.check()?.execution_order(), expected);
        }
        fixture.draft.nodes.reverse();
    }
    Ok(())
}

#[test]
fn canonical_digest_is_stable() -> TestResult {
    let mut fixture = Fixture::new()?;
    assert_eq!(fixture.freeze()?.digest().to_string(), GOLDEN_DIGEST);
    assert_eq!(fixture.freeze()?.digest().to_string(), GOLDEN_DIGEST);
    fixture.draft = decode(CSV_PLAN.as_bytes())?;
    assert_eq!(fixture.freeze()?.digest().to_string(), GOLDEN_DIGEST);
    Ok(())
}

#[test]
fn reordering_lists_and_map_keys_keeps_the_digest() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.set_arg("totals", "by", columns(&["customer", "region"])?)?;
    fixture.add_export("copy", "paid", "copy.csv")?;
    fixture.draft.outputs[0].replace_existing = true;
    let digest = fixture.freeze()?.digest();
    fixture.draft.nodes.reverse();
    assert_eq!(fixture.freeze()?.digest(), digest);
    fixture.draft.outputs.reverse();
    assert_eq!(fixture.freeze()?.digest(), digest);
    // Counter-check: the order of columns has a meaning.
    fixture.set_arg("totals", "by", columns(&["region", "customer"])?)?;
    assert_ne!(fixture.freeze()?.digest(), digest);

    let baseline = Fixture::new()?.freeze()?.digest();
    for (from, to) in [
        (
            r#"{"by": {"columns": ["customer"]}, "value": {"column": "amount"}}"#,
            r#"{"value": {"column": "amount"}, "by": {"columns": ["customer"]}}"#,
        ),
        (
            r#"{"step": "summary", "target": "summary.csv"}"#,
            r#"{"target": "summary.csv", "step": "summary"}"#,
        ),
    ] {
        let mut fixture = Fixture::new()?;
        fixture.draft = decode(edited(from, to).as_bytes())?;
        assert_eq!(fixture.freeze()?.digest(), baseline);
    }
    Ok(())
}

/// Collects digests of changed baselines and refuses a repeated one.
struct Digests(BTreeMap<String, String>);

impl Digests {
    fn add(&mut self, name: &str, change: impl FnOnce(&mut Fixture) -> TestResult) -> TestResult {
        let mut fixture = Fixture::new()?;
        change(&mut fixture)?;
        let frozen = fixture
            .freeze()
            .map_err(|error| TestError::Unexpected(format!("case `{name}`: {error}")))?;
        let earlier = self.0.insert(frozen.digest().to_string(), name.to_owned());
        assert_eq!(earlier, None, "`{name}` has the digest of an earlier case");
        Ok(())
    }
}

#[test]
fn every_execution_relevant_change_changes_digest() -> TestResult {
    let mut digests = Digests(BTreeMap::new());
    digests.add("baseline", |_| Ok(()))?;
    draft_changes(&mut digests)?;
    value_changes(&mut digests)?;
    contract_changes(&mut digests)?;
    binding_changes(&mut digests)
}

/// Fields of the draft. `schema_version` has only one value so far; the
/// golden digest pins it.
fn draft_changes(digests: &mut Digests) -> TestResult {
    digests.add("requested_env and env.revision", |f| {
        f.draft.requested_env = id("analysis@rev4")?;
        f.bindings.env.revision = id("analysis@rev4")?;
        Ok(())
    })?;
    digests.add("node.id", |f| {
        f.node("table")?.id = id("orders")?;
        f.set_input("paid", "data", step_ref("orders")?)
    })?;
    digests.add("node.operation", |f| {
        f.rename_operation(FILTER, "dataset.where@1")
    })?;
    digests.add("node.operation version", |f| {
        f.rename_operation(FILTER, "dataset.filter@2")
    })?;
    digests.add("node.inputs: other step", |f| {
        f.set_input("totals", "data", step_ref("table")?)
    })?;
    digests.add("node.depends_on", |f| {
        f.node("totals")?.depends_on.insert(id("table")?);
        Ok(())
    })?;
    digests.add("node.depends_on: other step", |f| {
        f.node("summary")?.depends_on.insert(id("table")?);
        Ok(())
    })?;
    digests.add("one more node and output", |f| {
        f.add_export("copy", "paid", "copy.csv")
    })?;
    digests.add("output.step", |f| {
        f.add_export("copy", "paid", "copy.csv")?;
        f.draft.outputs = vec![
            output("copy", "summary.csv")?,
            output("summary", "copy.csv")?,
        ];
        Ok(())
    })?;
    digests.add("output.replace_existing", |f| {
        f.draft.outputs[0].replace_existing = true;
        Ok(())
    })?;
    digests.add("output.target", |f| f.retarget("result.csv"))?;
    for (what, raise) in RESOURCES {
        digests.add(what, |f| {
            raise(&mut f.draft.requested_bounds);
            f.bounds.resources = f.draft.requested_bounds;
            Ok(())
        })?;
    }
    Ok(())
}

/// Every kind of input, constant, argument and expression.
fn value_changes(digests: &mut Digests) -> TestResult {
    let int = ArgType::Scalar(ScalarType::Int);
    digests.add("probe without values", |f| f.add_probe(int, [], []))?;
    for name in ["first", "second"] {
        digests.add(&format!("input name {name}"), |f| {
            f.add_probe(int, [(name, ValueRef::Literal(Literal::Int(7)))], [])
        })?;
    }
    for name in ["low", "high"] {
        digests.add(&format!("argument name {name}"), |f| {
            f.add_probe(int, [], [(name, ArgValue::Literal(Literal::Int(7)))])
        })?;
    }

    let artifact = stored_artifact()?;
    for (name, artifact) in [
        ("artifact", artifact.clone()),
        (
            "artifact.id",
            ArtifactRef {
                id: id("orders-2027")?,
                ..artifact.clone()
            },
        ),
        (
            "artifact.version",
            ArtifactRef {
                version: nz32(2)?,
                ..artifact.clone()
            },
        ),
        (
            "artifact.digest",
            ArtifactRef {
                digest: ContentDigest::of(b"other"),
                ..artifact.clone()
            },
        ),
        (
            "artifact.media_type",
            ArtifactRef {
                media_type: id("text/plain")?,
                ..artifact.clone()
            },
        ),
        (
            "artifact.size_bytes",
            ArtifactRef {
                size_bytes: 9,
                ..artifact
            },
        ),
    ] {
        digests.add(name, |f| {
            f.bindings.files.clear();
            f.set_input("table", "source", ValueRef::Artifact(artifact))
        })?;
    }

    for literal in [
        Literal::Bool(false),
        Literal::Bool(true),
        Literal::Int(0),
        Literal::Int(1),
        Literal::Int(-1),
        float(0.0)?,
        float(1.0)?,
        text(""),
        text("1"),
        text("true"),
    ] {
        digests.add(&format!("input {literal:?}"), |f| {
            f.add_probe(int, [("first", ValueRef::Literal(literal.clone()))], [])
        })?;
        digests.add(&format!("argument {literal:?}"), |f| {
            let ty = ArgType::Scalar(literal.scalar_type());
            f.add_probe(ty, [], [("low", ArgValue::Literal(literal.clone()))])
        })?;
        digests.add(&format!("expression {literal:?}"), |f| {
            f.set_predicate(eq(column("status")?, Expr::Literal(literal.clone())))
        })?;
    }

    digests.add("column", |f| {
        f.set_arg("totals", "value", ArgValue::Column(id("price")?))
    })?;
    // The last two would be equal without length prefixes.
    for names in [
        &["region"][..],
        &["customer", "region"],
        &["region", "customer"],
        &["ab", "c"],
        &["a", "bc"],
    ] {
        digests.add(&format!("columns {names:?}"), |f| {
            f.set_arg("totals", "by", columns(names)?)
        })?;
    }

    let (a, b, c) = (is_null("a")?, is_null("b")?, is_null("c")?);
    let paid = || Expr::Literal(text("paid"));
    for expr in [
        eq(column("state")?, paid()),
        eq(paid(), column("status")?),
        eq(column("status")?, column("paid")?),
        a.clone(),
        b.clone(),
        Expr::And(vec![a.clone(), b.clone()]),
        Expr::And(vec![b.clone(), a.clone()]),
        Expr::Or(vec![a.clone(), b.clone()]),
        Expr::And(vec![a.clone(), b.clone(), c.clone()]),
        Expr::And(vec![Expr::And(vec![a.clone(), b.clone()]), c.clone()]),
        Expr::And(vec![a, Expr::And(vec![b, c])]),
    ] {
        digests.add(&format!("{expr:?}"), |f| f.set_predicate(expr.clone()))?;
    }
    Ok(())
}

/// Fields of a contract, while draft and bindings stay the same.
fn contract_changes(digests: &mut Digests) -> TestResult {
    use ScalarType::{Bool, Float, Int, Text};
    let scalars = [Bool, Int, Float, Text];

    for name in ["extra", "other"] {
        digests.add(&format!("contract input {name}"), |f| {
            let spec = input(name, [ValueType::Dataset], false)?;
            f.contract(FILTER)?.inputs.push(spec);
            Ok(())
        })?;
        digests.add(&format!("contract argument {name}"), |f| {
            let spec = arg(name, ArgType::Predicate, false)?;
            f.contract(FILTER)?.args.push(spec);
            Ok(())
        })?;
    }
    digests.add("contract input required", |f| {
        f.contract(FILTER)?.inputs[0].required = false;
        Ok(())
    })?;
    digests.add("contract argument required", |f| {
        f.contract(FILTER)?.args[0].required = false;
        Ok(())
    })?;
    digests.add("contract input accepts less", |f| {
        f.contract(LOAD)?.inputs[0]
            .accepts
            .remove(&ValueType::Artifact);
        Ok(())
    })?;
    let more = scalars.map(ValueType::Scalar);
    for ty in more.into_iter().chain([ValueType::Dataset]) {
        digests.add(&format!("contract input accepts {ty:?}"), |f| {
            f.contract(LOAD)?.inputs[0].accepts.insert(ty);
            Ok(())
        })?;
    }
    let types = scalars.map(ArgType::Scalar);
    for ty in types.into_iter().chain([ArgType::Column, ArgType::Columns]) {
        digests.add(&format!("contract argument type {ty:?}"), |f| {
            f.contract(FILTER)?.args.push(arg("extra", ty, false)?);
            Ok(())
        })?;
    }

    // Nothing consumes the probe, so its result may have any type.
    for ty in more {
        digests.add(&format!("contract output {ty:?}"), |f| {
            f.add_probe(ArgType::Scalar(Int), [], [])?;
            f.contract(PROBE)?.output = ty;
            Ok(())
        })?;
    }
    for artifact in [false, true] {
        digests.add(&format!("contract output artifact: {artifact}"), |f| {
            f.add_probe(ArgType::Scalar(Int), [], [])?;
            let contract = f.contract(PROBE)?;
            contract.effects.push(EffectKind::WriteArtifact);
            if artifact {
                contract.output = ValueType::Artifact;
                f.add_output("probe", "probe.bin")?;
            }
            Ok(())
        })?;
    }

    for effect in [
        EffectKind::ReadFile,
        EffectKind::WriteArtifact,
        EffectKind::Network,
    ] {
        digests.add(&format!("contract effect {effect:?}"), |f| {
            f.contract(FILTER)?.effects.push(effect);
            Ok(())
        })?;
    }
    // Compared with "contract input accepts less", only the effect is gone.
    digests.add("contract effect without ReadArtifact", |f| {
        let contract = f.contract(LOAD)?;
        contract.inputs[0].accepts.remove(&ValueType::Artifact);
        contract.effects = vec![EffectKind::ReadFile];
        Ok(())
    })?;
    digests.add("contract concurrency", |f| {
        f.contract(FILTER)?.concurrency = ConcurrencyContract::Serial;
        Ok(())
    })
}

/// Fields of the bindings, while draft and contracts stay the same.
fn binding_changes(digests: &mut Digests) -> TestResult {
    let other = ContentDigest::of(b"other");
    digests.add("env.manifest", |f| {
        f.bindings.env.manifest = other;
        Ok(())
    })?;
    digests.add("worker", |f| {
        f.bindings.worker = other;
        Ok(())
    })?;
    for operation in [LOAD, FILTER] {
        digests.add(&format!("adapter.id of {operation}"), |f| {
            let bound = f.bindings.adapters.get_mut(&id(operation)?);
            bound.ok_or_else(missing("adapter"))?.id = id("polars-csv@1")?;
            Ok(())
        })?;
        digests.add(&format!("adapter.digest of {operation}"), |f| {
            let bound = f.bindings.adapters.get_mut(&id(operation)?);
            bound.ok_or_else(missing("adapter"))?.digest = other;
            Ok(())
        })?;
    }
    // Only the content changed; the path and the size are the same.
    digests.add("file.digest", |f| {
        let file = f.bindings.files.values_mut().next();
        file.ok_or_else(missing("file"))?.digest = other;
        Ok(())
    })?;
    digests.add("file.size_bytes", |f| {
        let file = f.bindings.files.values_mut().next();
        file.ok_or_else(missing("file"))?.size_bytes = 7;
        Ok(())
    })?;
    digests.add("file path", |f| {
        let content = f.bindings.files.pop_first();
        let (_, content) = content.ok_or_else(missing("file"))?;
        f.bindings.files.insert(id("in/orders.csv")?, content);
        f.set_input("table", "source", ValueRef::File(id("in/orders.csv")?))
    })?;
    // Each against the same draft, which asks to replace: `Absent` first.
    let old = ResolvedFile {
        digest: ContentDigest::of(b"old"),
        size_bytes: 3,
    };
    for (what, state) in [
        ("target absent", TargetState::Absent),
        ("target existing", TargetState::Existing(old.clone())),
        (
            "target content digest",
            TargetState::Existing(ResolvedFile {
                digest: other,
                ..old.clone()
            }),
        ),
        (
            "target size",
            TargetState::Existing(ResolvedFile {
                size_bytes: 4,
                ..old.clone()
            }),
        ),
    ] {
        digests.add(what, |f| {
            // A second export, or `Absent` would repeat `output.replace_existing`.
            f.draft.outputs[0].replace_existing = true;
            f.add_export("kept", "paid", "kept.csv")?;
            f.bindings.outputs.insert(id("summary.csv")?, state);
            Ok(())
        })?;
    }
    // `contract effect Network` above is the same plan with denied network.
    for targets in [
        vec![target("a.example", 443)?],
        vec![target("b.example", 443)?],
        vec![target("a.example", 80)?],
        vec![target("a.example", 443)?, target("b.example", 443)?],
    ] {
        digests.add(&format!("network {targets:?}"), |f| {
            f.bind_egress(targets.clone())
        })?;
    }
    Ok(())
}

// ----------------------------------------------------------------- reload

/// Stores draft and bindings as JSON and builds the plan again from them.
fn reload(fixture: &Fixture) -> TestResult<FrozenPlan> {
    let draft = serde_json::to_vec(&fixture.draft)?;
    let bindings = serde_json::to_vec(&fixture.bindings)?;
    let mut stored = Fixture::new()?;
    stored.contracts = Vec::new();
    for contract in &fixture.contracts {
        stored.contracts.push(Contract {
            id: contract.id.clone(),
            inputs: contract.inputs.clone(),
            args: contract.args.clone(),
            effects: contract.effects.clone(),
            ..*contract
        });
    }
    stored.bounds = fixture.bounds;
    stored.draft = decode_draft(&draft, &fixture.bounds.graph)?;
    stored.bindings = serde_json::from_slice(&bindings)?;
    Ok(stored.freeze()?)
}

#[test]
fn a_stored_plan_reloads_to_the_same_digest() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.bind_egress([target("data.example", 443)?])?;
    fixture.add_probe(
        ArgType::Scalar(ScalarType::Float),
        [("first", ValueRef::Artifact(stored_artifact()?))],
        [("low", ArgValue::Literal(float(0.1)?))],
    )?;
    fixture.node("totals")?.depends_on.insert(id("table")?);
    let frozen = fixture.freeze()?;
    // The digest itself is stored as JSON as well.
    let expected = serde_json::from_str(&serde_json::to_string(&frozen.digest())?)?;

    let reloaded = reload(&fixture)?;
    assert_eq!(reloaded, frozen);
    assert_eq!(reloaded.ensure_digest(&expected), Ok(()));

    // Counter-check: a store that changed one byte of content is noticed.
    fixture.bindings.worker = ContentDigest::of(b"other worker");
    assert_eq!(
        reload(&fixture)?.ensure_digest(&expected),
        Err(PyError::DigestMismatch)
    );
    Ok(())
}

/// The crate docs tell a host to store the draft and decode it again, so every
/// plan that can be frozen must also fit through the decoder.
#[test]
fn every_allowed_expression_depth_reloads() -> TestResult {
    for depth in 1..=MAX_EXPRESSION_DEPTH {
        // A comparison has two levels and is the deepest leaf in JSON.
        let mut compared = eq(column("status")?, Expr::Literal(text("paid")));
        for _ in 2..depth {
            compared = Expr::Or(vec![is_null("status")?, compared]);
        }
        for expr in [nested(depth)?, compared] {
            let mut fixture = Fixture::new()?;
            fixture.bounds.graph.max_expression_depth = depth.max(2);
            fixture.set_predicate(expr)?;
            let digest = fixture.freeze()?.digest();
            let reloaded = reload(&fixture)
                .map_err(|error| TestError::Unexpected(format!("depth {depth}: {error}")))?;
            assert_eq!(reloaded.ensure_digest(&digest), Ok(()));
        }
    }
    Ok(())
}
