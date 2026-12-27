//! Contract tests of the first-party operations, their catalog and the step
//! schema, through the public API only.
//!
//! `ir_contract.rs` tests the plan model with contracts of its own. Here the
//! contracts, schemas and steps of this crate are compared with literals.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use harw_digest::ContentDigest;
use harw_python_core::{
    AdapterIdentity, ArgSpec, ArgType, Catalog, CheckedDraft, ConcurrencyContract, EffectKind,
    EffectTemplate, ExecutionBounds, ExportCsv, Filter, GraphBounds, GroupSum, InputSpec,
    InvalidId, LoadCsv, NetworkScope, OperationCatalog, OperationContract, OperationDescriptor,
    OperationId, PlanDigest, PyError, ResolvedBindings, ResolvedEnv, ResolvedFile, ScalarType,
    StepId, TargetState, ValueType, decode_draft, freeze, may_overlap, schema_definitions,
    validate,
};
use serde_json::{Value, json};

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
const PROBE: &str = "test.probe@1";

// ---------------------------------------------------------------- fixtures

fn id<T: FromStr<Err = InvalidId>>(text: &str) -> TestResult<T> {
    Ok(text.parse()?)
}

/// Builds a contract from plain names.
fn contract(
    operation: &str,
    inputs: &[(&str, ValueType)],
    args: &[(&str, ArgType)],
    required: bool,
    output: ValueType,
    effects: &[EffectKind],
    concurrency: ConcurrencyContract,
) -> TestResult<OperationContract> {
    let inputs: TestResult<Vec<InputSpec>> = inputs
        .iter()
        .map(|(name, accepts)| {
            Ok(InputSpec {
                name: id(name)?,
                accepts: BTreeSet::from([*accepts]),
                required,
            })
        })
        .collect();
    let args: TestResult<Vec<ArgSpec>> = args
        .iter()
        .map(|(name, ty)| {
            Ok(ArgSpec {
                name: id(name)?,
                ty: *ty,
                required,
            })
        })
        .collect();
    Ok(OperationContract::new(
        id(operation)?,
        inputs?,
        args?,
        output,
        EffectTemplate::new(effects.iter().copied()),
        concurrency,
    )?)
}

/// An operation with the inputs and arguments that no first-party operation
/// has: artifacts and constants, all of them optional.
fn probe() -> TestResult<OperationDescriptor> {
    let contract = contract(
        PROBE,
        &[
            ("stored", ValueType::Artifact),
            ("limit", ValueType::Scalar(ScalarType::Int)),
        ],
        &[
            ("flag", ArgType::Scalar(ScalarType::Bool)),
            ("count", ArgType::Scalar(ScalarType::Int)),
            ("ratio", ArgType::Scalar(ScalarType::Float)),
            ("label", ArgType::Scalar(ScalarType::Text)),
        ],
        false,
        ValueType::Dataset,
        &[EffectKind::ReadArtifact],
        ConcurrencyContract::Serial,
    )?;
    Ok(OperationDescriptor::new(contract, "Takes everything else."))
}

/// The first-party catalog together with more operations.
fn catalog_with(
    more: impl IntoIterator<Item = OperationDescriptor>,
) -> TestResult<Result<Catalog, PyError>> {
    let own = Catalog::first_party()?;
    Ok(Catalog::assemble(own.iter().cloned().chain(more)))
}

fn check(plan: &Value, catalog: &Catalog) -> TestResult<Result<CheckedDraft, PyError>> {
    Ok(check_text(&plan.to_string(), catalog))
}

fn check_text(plan: &str, catalog: &Catalog) -> Result<CheckedDraft, PyError> {
    let draft = decode_draft(plan.as_bytes(), &GraphBounds::STANDARD)?;
    let bounds = ExecutionBounds {
        graph: GraphBounds::STANDARD,
        resources: draft.requested_bounds,
    };
    validate(draft, catalog, &bounds)
}

/// A plan with the given steps that exports `saved`.
fn plan(steps: &[Value]) -> Value {
    json!({
        "schema_version": 1,
        "requested_env": "analysis@rev3",
        "nodes": steps,
        "outputs": [{"step": "saved", "target": "saved.csv"}],
        "requested_bounds": {"wall_time_ms": 1, "cpu_time_ms": 1, "memory_bytes": 1,
            "output_bytes": 1, "max_processes": 1, "max_parallel_steps": 1},
    })
}

/// A valid plan around one step. The step may read the dataset `table` and the
/// artifact `saved`.
fn plan_around(step: &Value) -> Value {
    let mut plan = plan(&[
        json!({"id": "table", "operation": LOAD, "inputs": {"source": {"file": "orders.csv"}}}),
        json!({"id": "saved", "operation": EXPORT, "inputs": {"data": {"step": "table"}}}),
        step.clone(),
    ]);
    // An exported artifact must be used or be an output.
    if step.get("operation") == Some(&json!(EXPORT))
        && let Some(outputs) = plan.pointer_mut("/outputs").and_then(Value::as_array_mut)
    {
        outputs.push(json!({"step": "step", "target": "step.csv"}));
    }
    plan
}

fn digest(checked: CheckedDraft) -> TestResult<PlanDigest> {
    let adapters: TestResult<BTreeMap<_, _>> = checked
        .contracts()
        .keys()
        .map(|operation| {
            let adapter = AdapterIdentity {
                id: id("pandas-csv@2.2")?,
                digest: ContentDigest::of(b"adapter"),
            };
            Ok((operation.clone(), adapter))
        })
        .collect();
    let file = ResolvedFile {
        digest: ContentDigest::of(b"orders"),
        size_bytes: 6,
    };
    let bindings = ResolvedBindings {
        env: ResolvedEnv {
            revision: checked.draft().requested_env.clone(),
            manifest: ContentDigest::of(b"manifest"),
        },
        worker: ContentDigest::of(b"worker"),
        adapters: adapters?,
        files: checked
            .requested_files()
            .iter()
            .map(|name| (name.clone(), file.clone()))
            .collect(),
        outputs: checked
            .draft()
            .outputs
            .iter()
            .map(|output| (output.target.clone(), TargetState::Absent))
            .collect(),
        network: NetworkScope::Denied,
    };
    Ok(freeze(checked, bindings)?.digest())
}

// --------------------------------------------------------------- contracts

#[test]
fn first_party_operations_have_exactly_these_contracts() -> TestResult {
    use ConcurrencyContract::{IndependentInputs, Serial};
    use EffectKind::{ReadArtifact, ReadFile, WriteArtifact};
    use ValueType::{Artifact, Dataset, File};
    let predicate = [("predicate", ArgType::Predicate)];
    let grouping = [("by", ArgType::Columns), ("column", ArgType::Column)];
    let data = [("data", Dataset)];
    let read = [ReadArtifact];
    let write = [ReadArtifact, WriteArtifact];
    let expected = [
        (
            LoadCsv::descriptor()?,
            contract(
                LOAD,
                &[("source", File)],
                &[],
                true,
                Dataset,
                &[ReadFile],
                IndependentInputs,
            )?,
        ),
        (
            Filter::descriptor()?,
            contract(
                FILTER,
                &data,
                &predicate,
                true,
                Dataset,
                &read,
                IndependentInputs,
            )?,
        ),
        (
            GroupSum::descriptor()?,
            contract(
                GROUP_SUM,
                &data,
                &grouping,
                true,
                Dataset,
                &read,
                IndependentInputs,
            )?,
        ),
        (
            ExportCsv::descriptor()?,
            contract(EXPORT, &data, &[], true, Artifact, &write, Serial)?,
        ),
    ];
    let catalog = Catalog::first_party()?;
    for (descriptor, contract) in &expected {
        assert_eq!(descriptor.contract(), contract);
        // The catalog answers with the same declaration under the same key.
        assert_eq!(catalog.get(contract.id()), Some(descriptor));
        assert_eq!(catalog.contract(contract.id()), Some(contract));
        let summary = descriptor.summary();
        assert!(!summary.is_empty() && !summary.contains('\n'), "{summary}");
    }
    let ids: Vec<String> = catalog
        .iter()
        .map(|descriptor| descriptor.contract().id().to_string())
        .collect();
    assert_eq!(ids, [EXPORT, FILTER, GROUP_SUM, LOAD]);
    Ok(())
}

#[test]
fn an_id_may_not_repeat_across_sources_but_versions_may_coexist() -> TestResult {
    let own = Catalog::first_party()?;
    for name in ["load_csv", "filter", "group_sum", "export_csv"] {
        let other = |version: u32| -> TestResult<OperationDescriptor> {
            let contract = contract(
                &format!("dataset.{name}@{version}"),
                &[],
                &[],
                true,
                ValueType::Dataset,
                &[EffectKind::Network],
                ConcurrencyContract::Serial,
            )?;
            Ok(OperationDescriptor::new(contract, "From another source."))
        };
        let first: OperationId = id(&format!("dataset.{name}@1"))?;
        let second: OperationId = id(&format!("dataset.{name}@2"))?;
        let refused = Err(PyError::DuplicateOperation {
            operation: first.clone(),
        });
        assert_eq!(catalog_with([other(1)?])?, refused);
        // Even an equal declaration is a duplicate.
        assert_eq!(catalog_with(own.get(&first).cloned())?, refused);

        let both = catalog_with([other(2)?])??;
        assert_eq!(both.iter().count(), 5);
        assert_eq!(both.get(&first), own.get(&first));
        assert_eq!(both.get(&second), Some(&other(2)?));
        assert_eq!(own.get(&second), None);
    }
    Ok(())
}

// ----------------------------------------------------------------- schema

const LOAD_SCHEMA: &str = r##"{
  "type": "object",
  "additionalProperties": false,
  "required": ["id", "operation", "inputs"],
  "properties": {
    "id": {"type": "string"},
    "operation": {"const": "dataset.load_csv@1"},
    "inputs": {
      "type": "object",
      "additionalProperties": false,
      "required": ["source"],
      "properties": {
        "source": {"anyOf": [
          {"type": "object", "additionalProperties": false, "required": ["file"],
           "properties": {"file": {"type": "string"}}}
        ]}
      }
    },
    "args": {"type": "object", "additionalProperties": false, "required": [], "properties": {}},
    "depends_on": {"type": "array", "uniqueItems": true, "items": {"type": "string"}}
  }
}"##;

const FILTER_SCHEMA: &str = r##"{
  "type": "object",
  "additionalProperties": false,
  "required": ["id", "operation", "inputs", "args"],
  "properties": {
    "id": {"type": "string"},
    "operation": {"const": "dataset.filter@1"},
    "inputs": {
      "type": "object",
      "additionalProperties": false,
      "required": ["data"],
      "properties": {
        "data": {"anyOf": [
          {"type": "object", "additionalProperties": false, "required": ["step"],
           "properties": {"step": {"type": "string"}}}
        ]}
      }
    },
    "args": {
      "type": "object",
      "additionalProperties": false,
      "required": ["predicate"],
      "properties": {
        "predicate": {"type": "object", "additionalProperties": false, "required": ["expr"],
          "properties": {"expr": {"$ref": "#/$defs/predicate"}}}
      }
    },
    "depends_on": {"type": "array", "uniqueItems": true, "items": {"type": "string"}}
  }
}"##;

const GROUP_SUM_SCHEMA: &str = r##"{
  "type": "object",
  "additionalProperties": false,
  "required": ["id", "operation", "inputs", "args"],
  "properties": {
    "id": {"type": "string"},
    "operation": {"const": "dataset.group_sum@1"},
    "inputs": {
      "type": "object",
      "additionalProperties": false,
      "required": ["data"],
      "properties": {
        "data": {"anyOf": [
          {"type": "object", "additionalProperties": false, "required": ["step"],
           "properties": {"step": {"type": "string"}}}
        ]}
      }
    },
    "args": {
      "type": "object",
      "additionalProperties": false,
      "required": ["by", "column"],
      "properties": {
        "by": {"type": "object", "additionalProperties": false, "required": ["columns"],
          "properties": {"columns": {"type": "array", "minItems": 1, "uniqueItems": true,
            "items": {"type": "string"}}}},
        "column": {"type": "object", "additionalProperties": false, "required": ["column"],
          "properties": {"column": {"type": "string"}}}
      }
    },
    "depends_on": {"type": "array", "uniqueItems": true, "items": {"type": "string"}}
  }
}"##;

const EXPORT_SCHEMA: &str = r##"{
  "type": "object",
  "additionalProperties": false,
  "required": ["id", "operation", "inputs"],
  "properties": {
    "id": {"type": "string"},
    "operation": {"const": "dataset.export_csv@1"},
    "inputs": {
      "type": "object",
      "additionalProperties": false,
      "required": ["data"],
      "properties": {
        "data": {"anyOf": [
          {"type": "object", "additionalProperties": false, "required": ["step"],
           "properties": {"step": {"type": "string"}}}
        ]}
      }
    },
    "args": {"type": "object", "additionalProperties": false, "required": [], "properties": {}},
    "depends_on": {"type": "array", "uniqueItems": true, "items": {"type": "string"}}
  }
}"##;

/// One side of a comparison. Stands for `OPERAND` in [`DEFINITIONS`].
const OPERAND: &str = r##"{"anyOf": [
  {"type": "object", "additionalProperties": false, "required": ["column"],
   "properties": {"column": {"type": "string"}}},
  {"type": "object", "additionalProperties": false, "required": ["literal"],
   "properties": {"literal": {"anyOf": [
     {"type": "object", "additionalProperties": false, "required": ["bool"],
      "properties": {"bool": {"type": "boolean"}}},
     {"type": "object", "additionalProperties": false, "required": ["int"],
      "properties": {"int": {"type": "integer",
        "minimum": -9223372036854775808, "maximum": 9223372036854775807}}},
     {"type": "object", "additionalProperties": false, "required": ["float"],
      "properties": {"float": {"type": "string", "maxLength": 64,
        "pattern": "^[+-]?([0-9]+\\.?[0-9]*|\\.[0-9]+)([eE][+-]?[0-9]+)?$",
        "description": "finite decimal number as text, for example 0.1"}}},
     {"type": "object", "additionalProperties": false, "required": ["text"],
      "properties": {"text": {"type": "string"}}}
   ]}}}
]}"##;

const DEFINITIONS: &str = r##"{
  "predicate": {"anyOf": [
    {"type": "object", "additionalProperties": false, "required": ["eq"],
     "properties": {"eq": {
       "type": "object", "additionalProperties": false, "required": ["left", "right"],
       "properties": {"left": OPERAND, "right": OPERAND}}}},
    {"type": "object", "additionalProperties": false, "required": ["and"],
     "properties": {"and": {"type": "array", "minItems": 2,
       "items": {"$ref": "#/$defs/predicate"}}}},
    {"type": "object", "additionalProperties": false, "required": ["or"],
     "properties": {"or": {"type": "array", "minItems": 2,
       "items": {"$ref": "#/$defs/predicate"}}}},
    {"type": "object", "additionalProperties": false, "required": ["is_null"],
     "properties": {"is_null": {"type": "string"}}}
  ]},
  "artifact_ref": {
    "type": "object",
    "additionalProperties": false,
    "required": ["id", "version", "digest", "media_type", "size_bytes"],
    "properties": {
      "id": {"type": "string"},
      "version": {"type": "integer", "minimum": 1, "maximum": 4294967295},
      "digest": {"type": "string", "pattern": "^[0-9a-fA-F]{64}$"},
      "media_type": {"type": "string"},
      "size_bytes": {"type": "integer", "minimum": 0, "maximum": 18446744073709551615}
    }
  }
}"##;

#[test]
fn step_schemas_are_strict_and_stable() -> TestResult {
    for (descriptor, golden) in [
        (LoadCsv::descriptor()?, LOAD_SCHEMA),
        (Filter::descriptor()?, FILTER_SCHEMA),
        (GroupSum::descriptor()?, GROUP_SUM_SCHEMA),
        (ExportCsv::descriptor()?, EXPORT_SCHEMA),
    ] {
        let golden: Value = serde_json::from_str(golden)?;
        assert_eq!(descriptor.step_schema(), golden);
    }
    Ok(())
}

#[test]
fn schema_definitions_are_strict_and_stable() -> TestResult {
    let golden: Value = serde_json::from_str(&DEFINITIONS.replace("OPERAND", OPERAND))?;
    assert_eq!(schema_definitions(), golden);
    Ok(())
}

/// Every `$ref` below `schema`.
fn references<'a>(schema: &'a Value, found: &mut BTreeSet<&'a str>) {
    match schema {
        Value::Object(map) => {
            found.extend(map.get("$ref").and_then(Value::as_str));
            map.values().for_each(|value| references(value, found));
        }
        Value::Array(list) => list.iter().for_each(|value| references(value, found)),
        _ => {}
    }
}

#[test]
fn every_schema_reference_resolves() -> TestResult {
    let catalog = catalog_with([probe()?])??;
    let schemas: Vec<Value> = catalog
        .iter()
        .map(OperationDescriptor::step_schema)
        .collect();
    let document = json!({"$defs": schema_definitions()});
    let mut found = BTreeSet::new();
    for schema in schemas.iter().chain([&document]) {
        references(schema, &mut found);
    }
    let dangling: Vec<_> = found
        .iter()
        .filter(|reference| {
            let target = reference
                .strip_prefix('#')
                .and_then(|at| document.pointer(at));
            !target.is_some_and(Value::is_object)
        })
        .collect();
    assert!(dangling.is_empty(), "{dangling:?}");
    // Counter-check: the search does find references.
    let expected = BTreeSet::from(["#/$defs/artifact_ref", "#/$defs/predicate"]);
    assert_eq!(found, expected);
    Ok(())
}

// ----------------------------------------------------- schema and decoder

fn integer(value: &Value) -> Option<i128> {
    let signed = value.as_i64().map(i128::from);
    signed.or_else(|| value.as_u64().map(i128::from))
}

/// Whether `number` keeps the limit `rule` of the keyword `minimum` or `maximum`.
fn within(keyword: &str, rule: &Value, number: i128) -> TestResult<bool> {
    let limit = integer(rule).ok_or_else(missing("limit"))?;
    Ok(if keyword == "minimum" {
        number >= limit
    } else {
        number <= limit
    })
}

const FLOAT_PATTERN: &str = r"^[+-]?([0-9]+\.?[0-9]*|\.[0-9]+)([eE][+-]?[0-9]+)?$";
const DIGEST_PATTERN: &str = "^[0-9a-fA-F]{64}$";

/// Whether `text` matches `pattern`. Knows only the two patterns in use, each
/// written out by hand; any other pattern is an error.
fn matches_pattern(pattern: &str, text: &str) -> TestResult<bool> {
    let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    let unsigned = |text: &str| text.strip_prefix(['+', '-']).unwrap_or(text).to_owned();
    match pattern {
        FLOAT_PATTERN => {
            let number = unsigned(text);
            let (mantissa, exponent) = match number.split_once(['e', 'E']) {
                Some((mantissa, exponent)) => (mantissa, Some(unsigned(exponent))),
                None => (number.as_str(), None),
            };
            let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
            Ok(digits(whole)
                && digits(fraction)
                && !(whole.is_empty() && fraction.is_empty())
                && exponent.is_none_or(|text| !text.is_empty() && digits(&text)))
        }
        DIGEST_PATTERN => {
            Ok(text.chars().count() == 64 && text.chars().all(|char| char.is_ascii_hexdigit()))
        }
        other => Err(TestError::Unexpected(format!("pattern {other}"))),
    }
}

/// Whether `value` satisfies `schema`. Knows only the keywords in use; any
/// other keyword is an error, so that no rule is skipped silently.
fn conforms(schema: &Value, value: &Value, definitions: &Value) -> TestResult<bool> {
    let rules = schema.as_object().ok_or_else(missing("schema object"))?;
    let (object, list) = (value.as_object(), value.as_array());
    let count = |rule: &Value| -> TestResult<usize> {
        let limit = rule.as_u64().ok_or_else(missing("limit"))?;
        usize::try_from(limit).map_err(ctx("limit"))
    };
    for (keyword, rule) in rules {
        let holds = match keyword.as_str() {
            "description" => true,
            "$ref" => {
                let name = rule.as_str().and_then(|text| text.strip_prefix("#/$defs/"));
                let target = name.and_then(|name| definitions.get(name));
                conforms(
                    target.ok_or_else(missing("definition"))?,
                    value,
                    definitions,
                )?
            }
            "anyOf" => {
                let mut any = false;
                for choice in rule.as_array().ok_or_else(missing("choices"))? {
                    any |= conforms(choice, value, definitions)?;
                }
                any
            }
            "const" => value == rule,
            "type" => match rule.as_str() {
                Some("object") => object.is_some(),
                Some("array") => list.is_some(),
                Some("string") => value.is_string(),
                Some("boolean") => value.is_boolean(),
                Some("integer") => integer(value).is_some(),
                _ => return Err(TestError::Unexpected(format!("type {rule}"))),
            },
            "required" => {
                let names = rule.as_array().ok_or_else(missing("names"))?;
                let has = |name: &Value| {
                    let name = name.as_str();
                    name.is_some_and(|name| object.is_some_and(|map| map.contains_key(name)))
                };
                object.is_none() || names.iter().all(has)
            }
            "properties" => {
                let mut all = true;
                for (name, schema) in rule.as_object().ok_or_else(missing("properties"))? {
                    if let Some(value) = object.and_then(|map| map.get(name)) {
                        all &= conforms(schema, value, definitions)?;
                    }
                }
                all
            }
            "additionalProperties" => {
                assert_eq!(rule, &json!(false));
                let known = rules.get("properties").and_then(Value::as_object);
                let known = known.ok_or_else(missing("properties"))?;
                object.is_none_or(|map| map.keys().all(|name| known.contains_key(name)))
            }
            "items" => {
                let mut all = true;
                for item in list.into_iter().flatten() {
                    all &= conforms(rule, item, definitions)?;
                }
                all
            }
            "minItems" => {
                let least = count(rule)?;
                list.is_none_or(|list| list.len() >= least)
            }
            "uniqueItems" => {
                assert_eq!(rule, &json!(true));
                let repeated =
                    |list: &Vec<Value>| (1..list.len()).any(|at| list[..at].contains(&list[at]));
                !list.is_some_and(repeated)
            }
            "minimum" | "maximum" => match integer(value) {
                Some(number) => within(keyword, rule, number)?,
                None => true,
            },
            "pattern" => {
                let pattern = rule.as_str().ok_or_else(missing("pattern"))?;
                // Without a text the pattern must still be a known one.
                let matches = matches_pattern(pattern, value.as_str().unwrap_or_default())?;
                !value.is_string() || matches
            }
            "maxLength" => {
                let most = count(rule)?;
                value
                    .as_str()
                    .is_none_or(|text| text.chars().count() <= most)
            }
            other => return Err(TestError::Unexpected(format!("keyword {other}"))),
        };
        if !holds {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Schema and decoder, asked about the same step.
struct Judges {
    catalog: Catalog,
    definitions: Value,
}

impl Judges {
    fn new() -> TestResult<Self> {
        Ok(Self {
            catalog: catalog_with([probe()?])??,
            definitions: schema_definitions(),
        })
    }

    /// What the schema of `operation` says, and what decoder and validator say.
    fn ask(&self, operation: &str, step: &Value) -> TestResult<(bool, Option<PyError>)> {
        let descriptor = self.catalog.get(&id(operation)?);
        let schema = descriptor.ok_or_else(missing("operation"))?.step_schema();
        Ok((
            conforms(&schema, step, &self.definitions)?,
            check(&plan_around(step), &self.catalog)?.err(),
        ))
    }
}

fn paid() -> Value {
    json!({"eq": {"left": {"column": "status"}, "right": {"literal": {"text": "paid"}}}})
}

fn stored() -> Value {
    let digest = ContentDigest::of(b"artifact").to_string();
    json!({"id": "orders-2026", "version": 1, "digest": digest, "media_type": "text/csv",
        "size_bytes": 8})
}

/// One complete step per operation, called `step`.
fn valid_step(operation: &str) -> TestResult<Value> {
    let data = json!({"data": {"step": "table"}});
    let (inputs, args) = match operation {
        LOAD => (json!({"source": {"file": "other.csv"}}), json!({})),
        FILTER => (data, json!({"predicate": {"expr": paid()}})),
        GROUP_SUM => (
            data,
            json!({"by": {"columns": ["customer", "region"]}, "column": {"column": "amount"}}),
        ),
        EXPORT => (data, json!({})),
        PROBE => (
            json!({"stored": {"artifact": stored()}, "limit": {"literal": {"int": 3}}}),
            json!({
                "flag": {"literal": {"bool": true}},
                "count": {"literal": {"int": -1}},
                "ratio": {"literal": {"float": "0.5"}},
                "label": {"literal": {"text": "x"}},
            }),
        ),
        _ => return Err(TestError::Missing("operation")),
    };
    Ok(
        json!({"id": "step", "operation": operation, "inputs": inputs, "args": args,
        "depends_on": ["saved"]}),
    )
}

/// The valid step with the field `name` of the object at `parent` set or removed.
fn edited(operation: &str, parent: &str, name: &str, value: Option<Value>) -> TestResult<Value> {
    let mut step = valid_step(operation)?;
    let object = step.pointer_mut(parent).and_then(Value::as_object_mut);
    let object = object.ok_or_else(missing("parent object"))?;
    match value {
        Some(value) => object.insert(name.to_owned(), value),
        None => object.remove(name),
    };
    Ok(step)
}

#[test]
fn steps_accepted_by_the_decoder_satisfy_the_schema() -> TestResult {
    let judges = Judges::new()?;
    let mut steps = Vec::new();
    for operation in [LOAD, FILTER, GROUP_SUM, EXPORT, PROBE] {
        steps.push((operation, valid_step(operation)?));
        steps.push((operation, edited(operation, "", "depends_on", None)?));
    }
    for (operation, parent, name, value) in [
        (LOAD, "", "args", None),
        (EXPORT, "", "args", None),
        (PROBE, "", "args", None),
        (PROBE, "", "inputs", None),
        (PROBE, "/inputs", "stored", Some(json!({"step": "saved"}))),
        (
            PROBE,
            "/inputs/stored/artifact",
            "version",
            Some(json!(u32::MAX)),
        ),
        (
            PROBE,
            "/inputs/stored/artifact",
            "size_bytes",
            Some(json!(0)),
        ),
        (
            PROBE,
            "/args/ratio/literal",
            "float",
            Some(json!("1".repeat(64))),
        ),
        (
            GROUP_SUM,
            "/args/by",
            "columns",
            Some(json!(["one column"])),
        ),
    ] {
        steps.push((operation, edited(operation, parent, name, value)?));
    }
    let empty = json!({"is_null": "status"});
    let operand = |literal: Value| json!({"eq": {"left": {"literal": literal}, "right": {"column": "status"}}});
    for predicate in [
        empty.clone(),
        operand(json!({"bool": false})),
        operand(json!({"int": i64::MIN})),
        operand(json!({"float": "-1.5e3"})),
        operand(json!({"text": ""})),
        json!({"and": [paid(), empty]}),
        json!({"or": [empty, {"and": [paid(), empty, {"or": [paid(), paid()]}]}]}),
    ] {
        let step = edited(FILTER, "/args/predicate", "expr", Some(predicate))?;
        steps.push((FILTER, step));
    }
    for (operation, step) in steps {
        assert_eq!(judges.ask(operation, &step)?, (true, None), "{step}");
    }
    Ok(())
}

#[test]
fn wrong_steps_are_refused_by_schema_and_decoder() -> TestResult {
    let judges = Judges::new()?;
    for operation in [LOAD, FILTER, GROUP_SUM, EXPORT, PROBE] {
        let step = valid_step(operation)?;
        assert_eq!(judges.ask(operation, &step)?, (true, None), "{step}");
    }

    let expr = "/args/predicate/expr";
    let sides = "/args/predicate/expr/eq";
    let predicate = "/args/predicate";
    let artifact = "/inputs/stored/artifact";
    let literal = |value: Value| Some(json!({"literal": value}));
    // Operation, object, field, new value (or removed), reason of the decoder.
    let cases = [
        // Unknown fields on every level.
        (FILTER, "", "extra", Some(json!(1)), "unknown field `extra`"),
        (
            FILTER,
            sides,
            "extra",
            Some(json!(1)),
            "unknown field `extra`",
        ),
        (
            PROBE,
            artifact,
            "extra",
            Some(json!(1)),
            "unknown field `extra`",
        ),
        (
            FILTER,
            "/inputs",
            "extra",
            Some(json!({"step": "table"})),
            "unknown parameter `extra`",
        ),
        (
            FILTER,
            "/args",
            "extra",
            literal(json!({"int": 1})),
            "unknown parameter `extra`",
        ),
        (
            LOAD,
            "/args",
            "extra",
            literal(json!({"int": 1})),
            "unknown parameter `extra`",
        ),
        // Two tags at once.
        (
            FILTER,
            "/inputs/data",
            "file",
            Some(json!("orders.csv")),
            "expected",
        ),
        (FILTER, expr, "is_null", Some(json!("status")), "expected"),
        (
            FILTER,
            "/args/predicate/expr/eq/right/literal",
            "int",
            Some(json!(1)),
            "expected",
        ),
        // Missing parts.
        (FILTER, "", "id", None, "missing field `id`"),
        (FILTER, "", "operation", None, "missing field `operation`"),
        (
            FILTER,
            "",
            "inputs",
            None,
            "lacks the required parameter `data`",
        ),
        (
            FILTER,
            "",
            "args",
            None,
            "lacks the required parameter `predicate`",
        ),
        (
            FILTER,
            "/args",
            "predicate",
            None,
            "lacks the required parameter `predicate`",
        ),
        (
            GROUP_SUM,
            "/args",
            "by",
            None,
            "lacks the required parameter `by`",
        ),
        (
            GROUP_SUM,
            "/args",
            "column",
            None,
            "lacks the required parameter `column`",
        ),
        (
            LOAD,
            "/inputs",
            "source",
            None,
            "lacks the required parameter `source`",
        ),
        (
            EXPORT,
            "/inputs",
            "data",
            None,
            "lacks the required parameter `data`",
        ),
        (FILTER, sides, "right", None, "missing field `right`"),
        (PROBE, artifact, "digest", None, "missing field `digest`"),
        // Constants of the wrong kind.
        (
            FILTER,
            sides,
            "right",
            literal(json!({"float": 0.5})),
            "floating point `0.5`, expected a string",
        ),
        (
            FILTER,
            sides,
            "right",
            literal(json!({"int": 1.5})),
            "floating point `1.5`, expected i64",
        ),
        (
            FILTER,
            sides,
            "right",
            literal(json!({"int": "1"})),
            "expected i64",
        ),
        (
            FILTER,
            sides,
            "right",
            literal(json!({"bool": 1})),
            "expected a boolean",
        ),
        (
            FILTER,
            sides,
            "right",
            literal(json!({"text": 1})),
            "expected a string",
        ),
        (
            PROBE,
            "/args",
            "ratio",
            literal(json!({"float": 0.5})),
            "floating point `0.5`, expected a string",
        ),
        (
            PROBE,
            "/args",
            "ratio",
            literal(json!({"int": 1})),
            "`ratio` of step `step` has the wrong type",
        ),
        (
            PROBE,
            "/args",
            "ratio",
            literal(json!({"float": "1".repeat(65)})),
            "finite decimal text",
        ),
        (
            PROBE,
            "/inputs",
            "limit",
            literal(json!({"text": "3"})),
            "`limit` of step `step` has the wrong type",
        ),
        // Numbers out of range.
        (PROBE, artifact, "version", Some(json!(0)), "nonzero"),
        (
            PROBE,
            artifact,
            "version",
            Some(json!(4_294_967_296_u64)),
            "invalid value",
        ),
        (
            PROBE,
            artifact,
            "size_bytes",
            Some(json!(-1)),
            "invalid value",
        ),
        // Expressions that are no condition.
        (
            FILTER,
            predicate,
            "expr",
            Some(json!({"and": [paid()]})),
            "at least two conditions",
        ),
        (
            FILTER,
            predicate,
            "expr",
            Some(json!({"or": [paid()]})),
            "at least two conditions",
        ),
        (
            FILTER,
            predicate,
            "expr",
            Some(json!({"or": []})),
            "at least two conditions",
        ),
        (
            FILTER,
            predicate,
            "expr",
            Some(json!({"column": "status"})),
            "not a condition",
        ),
        (
            FILTER,
            predicate,
            "expr",
            Some(json!("status == 'paid'")),
            "unknown variant",
        ),
        (
            FILTER,
            sides,
            "left",
            Some(paid()),
            "a column or a literal on each side",
        ),
        // Column lists.
        (
            GROUP_SUM,
            "/args/by",
            "columns",
            Some(json!([])),
            "`by` of step `step` has the wrong type",
        ),
        (
            GROUP_SUM,
            "/args/by",
            "columns",
            Some(json!(["region", "region"])),
            "`by` of step `step` has the wrong type",
        ),
        (
            GROUP_SUM,
            "/args",
            "by",
            Some(json!({"column": "region"})),
            "`by` of step `step` has the wrong type",
        ),
        (
            GROUP_SUM,
            "/args",
            "column",
            Some(json!({"columns": ["amount"]})),
            "`column` of step `step` has the wrong type",
        ),
        // Sources, operation and dependencies.
        (
            LOAD,
            "/inputs",
            "source",
            Some(json!({"step": "table"})),
            "`source` of step `step` has the wrong type",
        ),
        (
            LOAD,
            "/inputs",
            "source",
            Some(json!({"artifact": stored()})),
            "`source` of step `step` has the wrong type",
        ),
        (
            FILTER,
            "/inputs",
            "data",
            Some(json!({"file": "orders.csv"})),
            "`data` of step `step` has the wrong type",
        ),
        (
            FILTER,
            "/inputs",
            "data",
            Some(json!({"live": "frame"})),
            "live object",
        ),
        (
            FILTER,
            "",
            "operation",
            Some(json!("dataset.filter@2")),
            "unknown operation `dataset.filter@2`",
        ),
        (
            FILTER,
            "",
            "depends_on",
            Some(json!(["table", "table"])),
            "repeated entry",
        ),
    ];
    let mut wrong = Vec::new();
    for (operation, parent, name, value, reason) in cases {
        let step = edited(operation, parent, name, value)?;
        let (conforms, error) = judges.ask(operation, &step)?;
        let error = error.map(|error| error.to_string());
        if conforms {
            wrong.push(format!("the schema accepts {step}"));
        }
        if !error.as_ref().is_some_and(|text| text.contains(reason)) {
            wrong.push(format!("expected `{reason}`, got {error:?} for {step}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Operation, object and field, and the value that carries a text there.
type Place = (&'static str, &'static str, &'static str, fn(&str) -> Value);

/// Asks schema and decoder about the texts in every place. Both must accept or
/// both must refuse, the decoder with `reason`.
fn assert_texts(places: &[Place], texts: &[(&str, bool)], reason: &str) -> TestResult {
    let judges = Judges::new()?;
    let mut wrong = Vec::new();
    for &(operation, parent, name, value) in places {
        for &(text, accepted) in texts {
            let step = edited(operation, parent, name, Some(value(text)))?;
            let (conforms, error) = judges.ask(operation, &step)?;
            let error = error.map(|error| error.to_string());
            if conforms != accepted {
                wrong.push(format!("schema, {parent}, {text:?}: {conforms}"));
            }
            let expected = match &error {
                None => accepted,
                Some(error) => !accepted && error.contains(reason),
            };
            if !expected {
                wrong.push(format!("decoder, {parent}, {text:?}: {error:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// The two places of a float: an argument and a side of a comparison.
const FLOATS: [Place; 2] = [
    (PROBE, "/args/ratio/literal", "float", |text| json!(text)),
    (
        FILTER,
        "/args/predicate/expr/eq/right",
        "literal",
        |text| json!({"float": text}),
    ),
];

#[test]
fn schema_and_decoder_agree_on_the_text_of_floats() -> TestResult {
    let texts = [
        ("1", true),
        ("1.", true),
        (".5", true),
        ("1.e5", true),
        (".5E-3", true),
        ("+1e-3", true),
        ("-0", true),
        ("007", true),
        ("1e308", true),
        // Too small for a float, but finite: it is read as zero.
        ("1e-999", true),
        ("", false),
        (".", false),
        ("-", false),
        ("+.", false),
        (".e1", false),
        ("e1", false),
        ("--1", false),
        ("1.2.3", false),
        ("1e", false),
        ("1e+", false),
        ("1e1.5", false),
        ("1e1e1", false),
        ("abc", false),
        ("NaN", false),
        ("inf", false),
        ("-infinity", false),
        ("0x1", false),
        ("1_000", false),
        ("1,5", false),
        ("1 ", false),
        (" 1", false),
        ("1\n", false),
        // A digit, but not an ASCII digit.
        ("\u{661}", false),
    ];
    assert_texts(&FLOATS, &texts, "finite decimal text")
}

/// Known gap: a pattern cannot limit the range, so the schema accepts a number
/// that is too large for a finite float. The decoder refuses it.
#[test]
fn only_the_decoder_refuses_a_float_out_of_range() -> TestResult {
    let judges = Judges::new()?;
    for (operation, parent, name, value) in FLOATS {
        for text in ["1e999", "-1e999"] {
            let step = edited(operation, parent, name, Some(value(text)))?;
            let (conforms, error) = judges.ask(operation, &step)?;
            assert!(conforms, "{step}");
            let error = error.ok_or_else(missing("error"))?.to_string();
            assert!(error.contains("finite decimal text"), "{error}");
        }
    }
    Ok(())
}

#[test]
fn schema_and_decoder_agree_on_the_text_of_digests() -> TestResult {
    let digest = |length: usize| "0123456789abcdef".repeat(5)[..length].to_owned();
    let places: [Place; 1] = [(PROBE, "/inputs/stored/artifact", "digest", |text| {
        json!(text)
    })];
    let texts = [
        (&*digest(64), true),
        (&*digest(64).to_uppercase(), true),
        (&*format!("{}ABCD", digest(60)), true),
        ("", false),
        (&*digest(63), false),
        (&*digest(65), false),
        (&*format!("{}g", digest(63)), false),
        (&*format!("{} ", digest(63)), false),
        (&*format!("{}\n", digest(64)), false),
        (&*format!("0x{}", digest(62)), false),
        // 64 characters, then 64 bytes.
        (&*format!("{}\u{e9}", digest(63)), false),
        (&*"\u{e9}".repeat(32), false),
    ];
    assert_texts(&places, &texts, "exactly 64 hexadecimal characters")
}

/// The numbers are written as text here: one beyond the bounds, a [`Value`]
/// would round some of them to a float.
#[test]
fn schema_and_decoder_agree_on_the_bounds_of_integers() -> TestResult {
    const PLACE: &str = "@number";
    let judges = Judges::new()?;
    let probe = probe()?.step_schema();
    let int = (i128::from(i64::MIN), i128::from(i64::MAX), "expected i64");
    let size = (0, i128::from(u64::MAX), "expected u64");
    let cases = [
        (
            edited(PROBE, "/inputs/limit/literal", "int", Some(json!(PLACE)))?,
            &probe,
            "/properties/inputs/properties/limit/anyOf/0/properties/literal/properties/int",
            int,
        ),
        (
            edited(PROBE, "/args/count/literal", "int", Some(json!(PLACE)))?,
            &probe,
            "/properties/args/properties/count/properties/literal/properties/int",
            int,
        ),
        (
            edited(
                FILTER,
                "/args/predicate/expr/eq/right",
                "literal",
                Some(json!({"int": PLACE})),
            )?,
            &judges.definitions,
            "/predicate/anyOf/0/properties/eq/properties/right/anyOf/1/properties/literal/anyOf/1/properties/int",
            int,
        ),
        (
            edited(
                PROBE,
                "/inputs/stored/artifact",
                "size_bytes",
                Some(json!(PLACE)),
            )?,
            &judges.definitions,
            "/artifact_ref/properties/size_bytes",
            size,
        ),
    ];
    let mut wrong = Vec::new();
    for (step, schema, path, (least, most, reason)) in cases {
        let rules = schema.pointer(path).ok_or_else(missing("number schema"))?;
        assert_eq!(rules.get("type"), Some(&json!("integer")), "{path}");
        let plan = plan_around(&step).to_string();
        let quoted = format!("\"{PLACE}\"");
        assert_eq!(plan.matches(&quoted).count(), 1, "{plan}");
        for (number, accepted) in [
            (least - 1, false),
            (least, true),
            (most, true),
            (most + 1, false),
        ] {
            let mut conforms = true;
            for keyword in ["minimum", "maximum"] {
                if let Some(rule) = rules.get(keyword) {
                    conforms &= within(keyword, rule, number)?;
                }
            }
            if conforms != accepted {
                wrong.push(format!("schema, {path}, {number}: {conforms}"));
            }
            let plan = plan.replace(&quoted, &number.to_string());
            let error = check_text(&plan, &judges.catalog).err();
            let error = error.map(|error| error.to_string());
            let expected = match &error {
                None => accepted,
                Some(error) => !accepted && error.contains(reason),
            };
            if !expected {
                wrong.push(format!("decoder, {path}, {number}: {error:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

// ----------------------------------------------------------------- digest

#[test]
fn the_summary_is_not_part_of_the_plan_digest() -> TestResult {
    let filter = Filter::descriptor()?;
    let catalog = |contract: &OperationContract, summary| {
        Catalog::assemble([
            LoadCsv::descriptor()?,
            ExportCsv::descriptor()?,
            OperationDescriptor::new(contract.clone(), summary),
        ])
    };
    let digest_under = |catalog: &Catalog| -> TestResult<PlanDigest> {
        digest(check(&plan_around(&valid_step(FILTER)?), catalog)??)
    };
    let before = catalog(filter.contract(), "Keeps some rows.")?;
    let after = catalog(filter.contract(), "Drops the other rows.")?;
    assert_ne!(before, after, "the catalogs must differ in the summary");
    assert_eq!(digest_under(&before)?, digest_under(&after)?);

    // Counter-check: the contract next to the summary is part of the digest.
    let serial = contract(
        FILTER,
        &[("data", ValueType::Dataset)],
        &[("predicate", ArgType::Predicate)],
        true,
        ValueType::Dataset,
        &[EffectKind::ReadArtifact],
        ConcurrencyContract::Serial,
    )?;
    let changed = catalog(&serial, "Keeps some rows.")?;
    assert_ne!(digest_under(&before)?, digest_under(&changed)?);
    Ok(())
}

// ---------------------------------------------------------------- overlap

/// ```text
/// left ---> left_open --> totals --> saved
///      \--> left_paid ..(depends_on).. late --> later
///      \--> reads, writes, sends, alone
/// right --> right_paid
///      \--> late
/// ```
/// `reads`, `writes`, `sends` and `alone` differ only in their declaration.
fn graph() -> TestResult<CheckedDraft> {
    use ConcurrencyContract::{IndependentInputs, Serial};
    use EffectKind::{Network, ReadArtifact, WriteArtifact};
    let declared = |name: &str, effects: &[EffectKind], concurrency| {
        let data = [("data", ValueType::Dataset)];
        let dataset = ValueType::Dataset;
        let contract = contract(name, &data, &[], true, dataset, effects, concurrency)?;
        Ok::<_, TestError>(OperationDescriptor::new(contract, "Test operation."))
    };
    let catalog = catalog_with([
        declared("test.reads@1", &[ReadArtifact], IndependentInputs)?,
        declared(
            "test.writes@1",
            &[ReadArtifact, WriteArtifact],
            IndependentInputs,
        )?,
        declared("test.sends@1", &[ReadArtifact, Network], IndependentInputs)?,
        declared("test.alone@1", &[ReadArtifact], Serial)?,
    ])??;

    let load = |name: &str, file: &str| json!({"id": name, "operation": LOAD, "inputs": {"source": {"file": file}}});
    let step = |name: &str, operation: &str, data: &str| {
        json!({
        "id": name, "operation": operation, "inputs": {"data": {"step": data}}})
    };
    let filter = |name: &str, data: &str, after: &[&str]| {
        json!({
        "id": name, "operation": FILTER, "inputs": {"data": {"step": data}},
        "args": {"predicate": {"expr": paid()}}, "depends_on": after})
    };
    let group = |name: &str, data: &str| {
        json!({
        "id": name, "operation": GROUP_SUM, "inputs": {"data": {"step": data}},
        "args": {"by": {"columns": ["customer"]}, "column": {"column": "amount"}}})
    };
    let plan = plan(&[
        load("left", "left.csv"),
        load("right", "right.csv"),
        filter("left_open", "left", &[]),
        filter("left_paid", "left", &[]),
        filter("right_paid", "right", &[]),
        filter("late", "right", &["left_paid"]),
        group("totals", "left_open"),
        group("later", "late"),
        step("saved", EXPORT, "totals"),
        step("reads", "test.reads@1", "left"),
        step("writes", "test.writes@1", "left"),
        step("sends", "test.sends@1", "left"),
        step("alone", "test.alone@1", "left"),
    ]);
    Ok(check(&plan, &catalog)??)
}

/// The pairs for which [`may_overlap`] does not answer `expected`, in either
/// order.
fn other_answers<'a>(
    expected: bool,
    pairs: &[(&'a str, &'a str)],
) -> TestResult<Vec<(&'a str, &'a str)>> {
    let graph = graph()?;
    let mut other = Vec::new();
    for &(one, two) in pairs {
        for (first, second) in [(one, two), (two, one)] {
            let (a, b): (StepId, StepId) = (id(first)?, id(second)?);
            if may_overlap(&graph, &a, &b) != expected {
                other.push((first, second));
            }
        }
    }
    Ok(other)
}

const NONE: [(&str, &str); 0] = [];

#[test]
fn independent_reading_steps_may_overlap() -> TestResult {
    let pairs = [
        ("left", "right"),
        ("left_open", "left_paid"),
        ("left_open", "right_paid"),
        ("left_paid", "totals"),
        ("right", "totals"),
        ("right_paid", "late"),
        ("reads", "left_open"),
    ];
    assert_eq!(other_answers(true, &pairs)?, NONE);
    Ok(())
}

#[test]
fn steps_that_wait_for_each_other_do_not_overlap() -> TestResult {
    let pairs = [
        ("left", "left_open"),
        ("left", "totals"),
        // Only through `depends_on`, directly and with data on both ends.
        ("left_paid", "late"),
        ("left_paid", "later"),
        ("left", "later"),
    ];
    assert_eq!(other_answers(false, &pairs)?, NONE);
    Ok(())
}

#[test]
fn the_declaration_alone_does_not_allow_overlap() -> TestResult {
    // `reads` has the same place in the graph and may overlap.
    assert_eq!(other_answers(true, &[("reads", "right")])?, NONE);
    let pairs = [
        ("writes", "right"),
        ("sends", "right"),
        ("alone", "right"),
        ("writes", "sends"),
        ("saved", "right"),
        ("saved", "left_paid"),
    ];
    assert_eq!(other_answers(false, &pairs)?, NONE);
    Ok(())
}

#[test]
fn a_step_does_not_overlap_itself_or_an_unknown_step() -> TestResult {
    let pairs = [
        ("left", "left"),
        ("left_open", "left_open"),
        ("left", "ghost"),
        ("ghost", "phantom"),
        ("ghost", "ghost"),
    ];
    assert_eq!(other_answers(false, &pairs)?, NONE);
    Ok(())
}
