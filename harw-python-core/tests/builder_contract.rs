//! Contract tests of the typed plan builder and the row expressions, through
//! the public API only.
//!
//! That a dataset cannot be built as an output is a `compile_fail` doctest on
//! `Builder`. The same mistake in a wire plan is tested here.

use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU32, NonZeroU64};
use std::path::Path;
use std::str::FromStr;

use harw_digest::ContentDigest;
use harw_python_core::{
    AdapterIdentity, ArgValue, Builder, Catalog, CheckedDraft, Dataset, EffectKind,
    ExecutionBounds, ExportCsv, Exported, Expr, FileRef, Filter, FiniteF64, GraphBounds, GroupSum,
    IdKind, IntoLiteral, InvalidId, Literal, LoadCsv, NetworkScope, PlanDigest, Predicate, PyError,
    PyPlan, PyPlanDraft, ResolvedBindings, ResolvedEnv, ResolvedFile, ResourceBounds, TargetState,
    ValueRef, col, decode_draft, freeze, sum, validate,
};
use serde_json::{Value, json};

harw_test_support::define_test_error!(
    pub(crate),
    Plan(PyError) => "plan",
    Id(InvalidId) => "id",
    Json(serde_json::Error) => "json"
);

/// The plan of [`paid_per_customer`] as a model would send it.
const WIRE_PLAN: &str = r#"{
  "schema_version": 1,
  "requested_env": "analysis@rev3",
  "nodes": [
    {"id": "load_csv_1", "operation": "dataset.load_csv@1",
     "inputs": {"source": {"file": "orders.csv"}}},
    {"id": "filter_2", "operation": "dataset.filter@1",
     "inputs": {"data": {"step": "load_csv_1"}},
     "args": {"predicate": {"expr": {"eq": {
       "left": {"column": "status"}, "right": {"literal": {"text": "paid"}}}}}}},
    {"id": "group_sum_3", "operation": "dataset.group_sum@1",
     "inputs": {"data": {"step": "filter_2"}},
     "args": {"by": {"columns": ["customer"]}, "column": {"column": "amount"}}},
    {"id": "export_csv_4", "operation": "dataset.export_csv@1",
     "inputs": {"data": {"step": "group_sum_3"}}}
  ],
  "outputs": [{"step": "export_csv_4", "target": "summary.csv"}],
  "requested_bounds": {"wall_time_ms": 60000, "cpu_time_ms": 50000,
    "memory_bytes": 268435456, "output_bytes": 1048576,
    "max_processes": 2, "max_parallel_steps": 1}
}"#;

// ---------------------------------------------------------------- fixtures

fn id<T: FromStr<Err = InvalidId>>(text: &str) -> TestResult<T> {
    Ok(text.parse()?)
}

fn bounds() -> TestResult<ResourceBounds> {
    let long = |value| NonZeroU64::new(value).ok_or_else(missing("non-zero u64"));
    let short = |value| NonZeroU32::new(value).ok_or_else(missing("non-zero u32"));
    Ok(ResourceBounds {
        wall_time_ms: long(60_000)?,
        cpu_time_ms: long(50_000)?,
        memory_bytes: long(268_435_456)?,
        output_bytes: long(1_048_576)?,
        max_processes: short(2)?,
        max_parallel_steps: short(1)?,
    })
}

/// A plan that has loaded `orders.csv`.
fn orders() -> TestResult<Builder<Dataset>> {
    Ok(PyPlan::builder(id("analysis@rev3")?, bounds()?).dataset(id("orders.csv")?))
}

fn export(plan: Builder<Dataset>) -> TestResult<Builder<Exported>> {
    Ok(plan.export_csv(id("summary.csv")?))
}

/// The typed form of [`WIRE_PLAN`], with another constant if needed.
fn paid_per_customer(status: &str) -> TestResult<PyPlanDraft> {
    let plan = orders()?
        .filter(col("status").eq(status))
        .group_by(["customer"])
        .aggregate(sum("amount"));
    Ok(export(plan)?.build()?)
}

fn decode(text: &str) -> Result<PyPlanDraft, PyError> {
    decode_draft(text.as_bytes(), &GraphBounds::STANDARD)
}

/// Validates with the first-party catalog. The host allows what is requested.
fn check(draft: PyPlanDraft) -> Result<CheckedDraft, PyError> {
    let bounds = ExecutionBounds {
        graph: GraphBounds::STANDARD,
        resources: draft.requested_bounds,
    };
    validate(draft, &Catalog::first_party()?, &bounds)
}

fn digest(checked: CheckedDraft) -> TestResult<PlanDigest> {
    let mut adapters = BTreeMap::new();
    for operation in checked.contracts().keys() {
        let adapter = AdapterIdentity {
            id: id("pandas-csv@2.2")?,
            digest: ContentDigest::of(b"adapter"),
        };
        adapters.insert(operation.clone(), adapter);
    }
    let file = ResolvedFile {
        digest: ContentDigest::of(b"orders"),
        size_bytes: 6,
    };
    let files = checked.requested_files().iter();
    let bindings = ResolvedBindings {
        env: ResolvedEnv {
            revision: checked.draft().requested_env.clone(),
            manifest: ContentDigest::of(b"manifest"),
        },
        worker: ContentDigest::of(b"worker"),
        adapters,
        files: files.map(|name| (name.clone(), file.clone())).collect(),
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

/// The declared effects of every step.
fn effects(checked: &CheckedDraft) -> TestResult<BTreeMap<String, Vec<EffectKind>>> {
    let mut found = BTreeMap::new();
    for node in &checked.draft().nodes {
        let contract = checked.contracts().get(&node.operation);
        let contract = contract.ok_or_else(missing("contract"))?;
        found.insert(node.id.to_string(), contract.effects().iter().collect());
    }
    Ok(found)
}

fn column(name: &str) -> TestResult<Box<Expr>> {
    Ok(Box::new(Expr::Column(id(name)?)))
}

/// `name` equals the constant, as plan data.
fn equals(name: &str, literal: Literal) -> TestResult<Expr> {
    Ok(Expr::Eq {
        left: column(name)?,
        right: Box::new(Expr::Literal(literal)),
    })
}

/// The predicate of a plan that has it in its second step, read from the draft.
fn predicate_in_plan(predicate: Predicate) -> TestResult<Expr> {
    let draft = export(orders()?.filter(predicate))?.build()?;
    let node = draft.nodes.get(1).ok_or_else(missing("second step"))?;
    match node.args.get("predicate") {
        Some(ArgValue::Expr(expr)) => Ok(expr.clone()),
        other => Err(TestError::Unexpected(format!("{other:?}"))),
    }
}

// --------------------------------------------------------------- lowering

#[test]
fn typed_and_wire_csv_plans_lower_identically() -> TestResult {
    use EffectKind::{ReadArtifact, ReadFile, WriteArtifact};
    let typed = paid_per_customer("paid")?;
    let wire = decode(WIRE_PLAN)?;
    assert_eq!(typed, wire);

    let (typed, wire) = (check(typed)?, check(wire)?);
    assert_eq!(typed, wire);
    let expected = [
        ("load_csv_1", vec![ReadFile]),
        ("filter_2", vec![ReadArtifact]),
        ("group_sum_3", vec![ReadArtifact]),
        ("export_csv_4", vec![ReadArtifact, WriteArtifact]),
    ];
    let expected = expected.map(|(step, effects)| (step.to_owned(), effects));
    assert_eq!(effects(&typed)?, BTreeMap::from(expected));
    assert_eq!(effects(&wire)?, effects(&typed)?);
    let frozen = digest(typed)?;
    assert_eq!(frozen, digest(wire)?);

    // Counter-check: another constant is another plan.
    assert_ne!(frozen, digest(check(paid_per_customer("open")?)?)?);
    Ok(())
}

#[test]
fn replacing_csv_pipeline_matches_wire_and_preserves_operation_contracts() -> TestResult {
    let typed = orders()?
        .filter(col("status").eq("paid"))
        .group_by(["customer"])
        .aggregate(sum("amount"))
        .export_csv_replacing(id("summary.csv")?)
        .build()?;
    let mut wire: Value = serde_json::from_str(WIRE_PLAN)?;
    wire["outputs"][0]["replace_existing"] = json!(true);
    let wire = decode(&serde_json::to_string(&wire)?)?;
    assert_eq!(typed, wire);

    let typed = check(typed)?;
    let wire = check(wire)?;
    let default_export = check(decode(WIRE_PLAN)?)?;
    // Replacement changes the output request, never the adapter or its effects.
    assert_eq!(typed.contracts(), default_export.contracts());
    assert_eq!(effects(&typed)?, effects(&default_export)?);
    let replacing = digest(typed)?;
    assert_eq!(replacing, digest(wire)?);
    assert_ne!(replacing, digest(default_export)?);
    Ok(())
}

#[test]
fn node_constructors_give_the_steps_of_the_wire_plan() -> TestResult {
    let predicate = equals("status", Literal::Text("paid".to_owned()))?;
    let nodes = [
        LoadCsv::node(id("load_csv_1")?, id("orders.csv")?)?,
        Filter::node(id("filter_2")?, id("load_csv_1")?, predicate)?,
        GroupSum::node(
            id("group_sum_3")?,
            id("filter_2")?,
            vec![id("customer")?],
            id("amount")?,
        )?,
        ExportCsv::node(id("export_csv_4")?, id("group_sum_3")?)?,
    ];
    assert_eq!(decode(WIRE_PLAN)?.nodes, nodes);
    Ok(())
}

#[test]
fn steps_are_named_after_operation_and_position() -> TestResult {
    let plan = orders()?
        .filter(col("status").eq("paid"))
        .filter(col("customer").is_null())
        .group_by(["customer", "region"])
        .aggregate(sum("amount"))
        .group_by(["region"])
        .aggregate(sum("amount"));
    let draft = export(plan)?.build()?;
    let names: Vec<&str> = draft.nodes.iter().map(|node| node.id.as_str()).collect();
    assert_eq!(
        names,
        [
            "load_csv_1",
            "filter_2",
            "filter_3",
            "group_sum_4",
            "group_sum_5",
            "export_csv_6"
        ]
    );
    // Every step after the first reads exactly the one before it.
    for (before, node) in draft.nodes.iter().zip(draft.nodes.iter().skip(1)) {
        let data = ValueRef::Step(before.id.clone());
        assert_eq!(node.inputs, BTreeMap::from([(id("data")?, data)]));
        assert_eq!(node.depends_on, BTreeSet::new());
    }
    let outputs: Vec<_> = draft
        .outputs
        .iter()
        .map(|output| (output.step.as_str(), output.target.as_str()))
        .collect();
    assert_eq!(outputs, [("export_csv_6", "summary.csv")]);
    Ok(())
}

#[test]
fn a_builder_plan_passes_the_first_party_catalog() -> TestResult {
    let open = col("status").eq("open").or(col("status").is_null());
    let plan = orders()?
        .filter(open.and(col("rate").eq(0.5)))
        .filter(col("active").eq(true).and(col("year").eq(2026)))
        .group_by(["customer", "region"])
        .aggregate(sum("amount"));
    let draft = export(plan)?.build()?;
    let checked = check(draft.clone())?;
    assert_eq!(checked.draft(), &draft);
    assert_eq!(
        checked.execution_order(),
        [
            "load_csv_1",
            "filter_2",
            "filter_3",
            "group_sum_4",
            "export_csv_5"
        ]
    );
    assert_eq!(
        checked.requested_files(),
        &BTreeSet::from([id("orders.csv")?])
    );
    // Counter-check: the catalog decides. Without the filter it is refused.
    let smaller = Catalog::assemble([
        LoadCsv::descriptor()?,
        GroupSum::descriptor()?,
        ExportCsv::descriptor()?,
    ])?;
    let bounds = ExecutionBounds {
        graph: GraphBounds::STANDARD,
        resources: draft.requested_bounds,
    };
    assert_eq!(
        validate(draft, &smaller, &bounds).err(),
        Some(PyError::UnknownOperation {
            step: id("filter_2")?,
            operation: id("dataset.filter@1")?,
        })
    );
    Ok(())
}

#[test]
fn only_the_replacing_export_asks_to_replace() -> TestResult {
    let plan = |replace: bool| -> TestResult<PyPlanDraft> {
        let data = orders()?;
        let target: FileRef = id("summary.csv")?;
        let exported = if replace {
            data.export_csv_replacing(target)
        } else {
            data.export_csv(target)
        };
        Ok(exported.build()?)
    };
    let (keeping, replacing) = (plan(false)?, plan(true)?);
    assert!(!keeping.outputs[0].replace_existing);
    assert!(replacing.outputs[0].replace_existing);
    // Nothing else differs.
    let mut expected = keeping;
    expected.outputs[0].replace_existing = true;
    assert_eq!(replacing, expected);
    Ok(())
}

// --------------------------------------------------------------- only data

#[test]
fn filter_predicate_is_data_not_eval() -> TestResult {
    for source in [
        "__import__('os').system('true')",
        "paid' or 1 == 1 or 'x' == '",
        r#"{"column": "status"}"#,
        "{status}",
        "None",
        "1",
        "line one\nline two",
        "",
    ] {
        let expected = equals("status", Literal::Text(source.to_owned()))?;
        assert_eq!(predicate_in_plan(col("status").eq(source))?, expected);

        // It is one text on the wire, and stays one after decoding.
        let draft = paid_per_customer(source)?;
        let wire = serde_json::to_value(&draft)?;
        assert_eq!(
            wire.pointer("/nodes/1/args/predicate"),
            Some(&json!({"expr": {"eq": {
                "left": {"column": "status"}, "right": {"literal": {"text": source}}}}}))
        );
        assert_eq!(decode(&wire.to_string())?, draft);
        assert_eq!(check(draft.clone())?.draft(), &draft);
    }
    // A column whose name looks like a condition is still one column.
    let odd = "amount > 1 or True";
    assert_eq!(
        predicate_in_plan(col(odd).is_null())?,
        Expr::IsNull(id(odd)?)
    );
    Ok(())
}

#[test]
fn building_does_not_execute() -> TestResult {
    let (source, target) = ("no-such-input/orders.csv", "no-such-output.csv");
    let absent = || !Path::new(source).exists() && !Path::new(target).exists();
    assert!(absent(), "the paths must not exist before the test");
    let build = || -> TestResult<PyPlanDraft> {
        let plan = PyPlan::builder(id("no-such-environment")?, bounds()?)
            .dataset(id(source)?)
            .filter(col("no such column").eq("x"))
            .export_csv(id(target)?);
        Ok(plan.build()?)
    };
    let draft = build()?;
    assert!(absent(), "building must not create a file");
    let checked = check(draft.clone())?;
    assert_eq!(checked.requested_files(), &BTreeSet::from([id(source)?]));
    assert!(absent(), "validating must not create a file");

    // The whole result is this document, and building again gives it again.
    let expected = json!({
        "schema_version": 1,
        "requested_env": "no-such-environment",
        "nodes": [
            {"id": "load_csv_1", "operation": "dataset.load_csv@1",
             "inputs": {"source": {"file": source}}},
            {"id": "filter_2", "operation": "dataset.filter@1",
             "inputs": {"data": {"step": "load_csv_1"}},
             "args": {"predicate": {"expr": {"eq": {
                "left": {"column": "no such column"}, "right": {"literal": {"text": "x"}}}}}}},
            {"id": "export_csv_3", "operation": "dataset.export_csv@1",
             "inputs": {"data": {"step": "filter_2"}}},
        ],
        "outputs": [{"step": "export_csv_3", "target": target}],
        "requested_bounds": {"wall_time_ms": 60000, "cpu_time_ms": 50000,
            "memory_bytes": 268_435_456, "output_bytes": 1_048_576,
            "max_processes": 2, "max_parallel_steps": 1},
    });
    assert_eq!(serde_json::to_value(&draft)?, expected);
    assert_eq!(build()?, draft);
    Ok(())
}

#[test]
fn invalid_output_use() -> TestResult {
    let mut plan: Value = serde_json::from_str(WIRE_PLAN)?;
    assert_eq!(check(decode(&plan.to_string())?).err(), None);
    for step in ["load_csv_1", "filter_2", "group_sum_3"] {
        let output = plan.pointer_mut("/outputs/0/step");
        *output.ok_or_else(missing("output"))? = json!(step);
        // The decoder knows no operations; the validator refuses the plan.
        let draft = decode(&plan.to_string())?;
        assert_eq!(
            check(draft).err(),
            Some(PyError::OutputNotArtifact { step: id(step)? })
        );
    }
    Ok(())
}

// ------------------------------------------------------------ expressions

/// The condition "column `name` is empty", which is easy to tell apart.
fn part(name: &str) -> Predicate {
    col(name).is_null()
}

fn parts(names: &[&str]) -> TestResult<Vec<Expr>> {
    names
        .iter()
        .map(|name| Ok(Expr::IsNull(id(name)?)))
        .collect()
}

type Join = fn(Predicate, Predicate) -> Predicate;
type Wrap = fn(Vec<Expr>) -> Expr;

#[test]
fn chained_conditions_are_flat_in_every_nesting_order() -> TestResult {
    let cases: [(Join, Wrap); 2] = [(Predicate::and, Expr::And), (Predicate::or, Expr::Or)];
    for (join, wrap) in cases {
        let [a, b, c, d] = ["a", "b", "c", "d"].map(|name| move || part(name));
        let expected = wrap(parts(&["a", "b", "c", "d"])?);
        for (nesting, predicate) in [
            ("((ab)c)d", join(join(join(a(), b()), c()), d())),
            ("(a(bc))d", join(join(a(), join(b(), c())), d())),
            ("(ab)(cd)", join(join(a(), b()), join(c(), d()))),
            ("a((bc)d)", join(a(), join(join(b(), c()), d()))),
            ("a(b(cd))", join(a(), join(b(), join(c(), d())))),
        ] {
            assert_eq!(predicate_in_plan(predicate)?, expected, "{nesting}");
        }
        // Counter-check: the order of the conditions is kept.
        assert_ne!(
            predicate_in_plan(join(b(), a()))?,
            wrap(parts(&["a", "b"])?)
        );
    }
    Ok(())
}

#[test]
fn a_condition_of_the_other_kind_stays_nested() -> TestResult {
    let cases: [(Join, Join, Wrap, Wrap); 2] = [
        (Predicate::and, Predicate::or, Expr::And, Expr::Or),
        (Predicate::or, Predicate::and, Expr::Or, Expr::And),
    ];
    for (outer, inner, wrap_outer, wrap_inner) in cases {
        let [a, b, c, d] = ["a", "b", "c", "d"].map(|name| move || part(name));
        let single = |name: &str| -> TestResult<Expr> { Ok(Expr::IsNull(id(name)?)) };
        let pair =
            |one: &str, two: &str| -> TestResult<Expr> { Ok(wrap_inner(parts(&[one, two])?)) };
        let inner_left = outer(inner(a(), b()), c());
        assert_eq!(
            predicate_in_plan(inner_left)?,
            wrap_outer(vec![pair("a", "b")?, single("c")?])
        );
        let inner_middle = outer(outer(a(), inner(b(), c())), d());
        assert_eq!(
            predicate_in_plan(inner_middle)?,
            wrap_outer(vec![single("a")?, pair("b", "c")?, single("d")?])
        );
        let inner_both = outer(inner(a(), b()), inner(c(), d()));
        assert_eq!(
            predicate_in_plan(inner_both)?,
            wrap_outer(vec![pair("a", "b")?, pair("c", "d")?])
        );
    }
    Ok(())
}

#[test]
fn every_constant_keeps_its_type() -> TestResult {
    fn assert_literal(value: impl IntoLiteral, expected: Literal) -> TestResult {
        let predicate = col("value").eq(value);
        let expected = equals("value", expected)?;
        assert_eq!(predicate.clone().into_expr()?, expected);
        assert_eq!(predicate_in_plan(predicate.clone())?, expected);
        check(export(orders()?.filter(predicate))?.build()?)?;
        Ok(())
    }
    let float = |value| Ok::<_, TestError>(Literal::Float(FiniteF64::new(value)?));
    for value in [true, false] {
        assert_literal(value, Literal::Bool(value))?;
    }
    for value in [i64::MIN, -1, 0, 1, i64::MAX] {
        assert_literal(value, Literal::Int(value))?;
    }
    // A whole float stays a float.
    for value in [0.1, 1.0, f64::MIN, f64::MAX, f64::MIN_POSITIVE] {
        assert_literal(value, float(value)?)?;
    }
    assert_literal(-0.0, float(0.0)?)?;
    for value in ["", "true", "1", "0.1"] {
        assert_literal(value, Literal::Text(value.to_owned()))?;
    }
    Ok(())
}

// ----------------------------------------------------------------- errors

#[test]
fn build_reports_the_first_invalid_name_or_number() -> TestResult {
    let name = PyError::InvalidId(InvalidId::Malformed {
        kind: IdKind::Column,
    });
    let number = PyError::InvalidNumber;
    let long = "c".repeat(257);
    let good = || col("status").eq("paid");
    let bad_number = || col("rate").eq(f64::NAN);
    let bad_name = || col("").is_null();
    let start = orders()?;
    let plan = || start.clone();
    let grouped = |columns: &[&'static str], column: &str| {
        plan()
            .group_by(columns.iter().copied())
            .aggregate(sum(column))
    };
    let cases = [
        ("empty column", plan().filter(bad_name()), &name),
        ("long column", plan().filter(col(&long).eq(1)), &name),
        (
            "invisible character",
            plan().filter(col("a\u{202e}b").is_null()),
            &name,
        ),
        ("group column", grouped(&["customer", ""], "amount"), &name),
        ("summed column", grouped(&["customer"], ""), &name),
        ("not a number", plan().filter(bad_number()), &number),
        (
            "infinite",
            plan().filter(col("rate").eq(f64::INFINITY)),
            &number,
        ),
        (
            "minus infinite",
            plan().filter(col("rate").eq(f64::NEG_INFINITY)),
            &number,
        ),
        // Valid parts and steps around an error do not hide it.
        ("right of and", plan().filter(good().and(bad_name())), &name),
        (
            "left of or",
            plan().filter(bad_number().or(good())),
            &number,
        ),
        (
            "before a good step",
            plan().filter(bad_name()).filter(good()),
            &name,
        ),
        // Of two errors the first one wins, whichever kind it is.
        ("name, number", plan().filter(col("").eq(f64::NAN)), &name),
        (
            "number and name",
            plan().filter(bad_number().and(bad_name())),
            &number,
        ),
        (
            "name or number",
            plan().filter(bad_name().or(bad_number())),
            &name,
        ),
        (
            "number, then name",
            plan().filter(bad_number()).filter(bad_name()),
            &number,
        ),
        (
            "name, then number",
            plan().filter(bad_name()).filter(bad_number()),
            &name,
        ),
        (
            "number, then group column",
            plan()
                .filter(bad_number())
                .group_by([""])
                .aggregate(sum("")),
            &number,
        ),
        (
            "group column, then number",
            grouped(&[""], "amount").filter(bad_number()),
            &name,
        ),
    ];
    let mut wrong = Vec::new();
    for (case, plan, expected) in cases {
        let result = export(plan)?.build();
        if result.as_ref().err() != Some(expected) {
            wrong.push(format!("{case}: {:?}", result.err()));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");

    // Counter-check: without the bad parts the same calls build a plan.
    let plan = grouped(&["customer"], "amount").filter(good().and(col("rate").eq(0.5)));
    assert_eq!(export(plan)?.build()?.nodes.len(), 4);
    let longest = "c".repeat(256);
    export(orders()?.filter(col(&longest).eq(1)))?.build()?;
    Ok(())
}

#[test]
fn expressions_report_their_own_error() {
    let name = PyError::InvalidId(InvalidId::Malformed {
        kind: IdKind::Column,
    });
    assert_eq!(col("").is_null().into_expr(), Err(name.clone()));
    assert_eq!(sum("").into_column(), Err(name));
    let infinite = f64::INFINITY.into_literal();
    assert_eq!(infinite, Err(PyError::InvalidNumber));
}

#[test]
fn empty_and_repeated_group_columns_are_refused_by_validate() -> TestResult {
    let grouped = |columns: &[&'static str]| -> TestResult<PyPlanDraft> {
        let plan = orders()?.group_by(columns.iter().copied());
        // The builder accepts the list: every single name is valid.
        Ok(export(plan.aggregate(sum("amount")))?.build()?)
    };
    assert_eq!(check(grouped(&["customer", "region"])?).err(), None);
    for columns in [&[][..], &["customer", "customer"], &["a", "b", "a"]] {
        assert_eq!(
            check(grouped(columns)?).err(),
            Some(PyError::TypeMismatch {
                step: id("group_sum_2")?,
                name: id("by")?,
            }),
            "{columns:?}"
        );
    }
    Ok(())
}
