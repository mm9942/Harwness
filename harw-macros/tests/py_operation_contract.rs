//! Exercise the syntax module independently of the proc-macro entry point.
#[path = "../src/py_operation.rs"]
mod py_operation;

use proc_macro2::TokenStream;
use quote::quote;

const FILTER: &str = r#"DatasetFilter {
    id: "dataset.filter@1",
    input: DatasetRef,
    args: FilterExpr,
    output: DatasetRef,
    effects: [ReadArtifact],
    concurrency: IndependentInputs,
    backend: DatasetAdapter,
}"#;

fn rejects(source: &str, diagnostic: &str) {
    let result = py_operation::expand(source.parse().unwrap(), |_| {
        panic!("invalid declaration reached lowering")
    });
    let error = result.unwrap_err().to_string();
    assert!(error.contains(diagnostic), "{error}");
}

#[test]
fn reject_duplicate_operation_ids_in_declaration() {
    let other = FILTER.replace("DatasetFilter", "AnotherFilter");
    rejects(&format!("{FILTER}, {other}"), "duplicate operation id");
}

#[test]
fn reject_duplicate_names() {
    for name in ["DatasetFilter", "r#DatasetFilter"] {
        let other = FILTER.replace("@1", "@2").replace("DatasetFilter", name);
        rejects(&format!("{FILTER}, {other}"), "duplicate operation name");
    }
}

#[test]
fn reject_missing_effects_and_concurrency() {
    rejects(
        &FILTER.replace("effects: [ReadArtifact],", ""),
        "expected field effects",
    );
    rejects(&FILTER.replace("[ReadArtifact]", "[]"), "explicit effect");
    rejects(
        &FILTER.replace("concurrency: IndependentInputs,", ""),
        "expected field concurrency",
    );
}

#[test]
fn reject_unsupported_argument_schema() {
    for ty in ["Vec<Value>", "serde_json::Value", "Value", "JsonValue", "r#Value"] {
        rejects(
            &FILTER.replace("FilterExpr", ty),
            "unsupported argument schema",
        );
    }
}

#[test]
fn reject_invalid_versions_and_extra_fields() {
    for suffix in ["", "@0", "@01", "@1@2", "@latest"] {
        rejects(&FILTER.replace("@1", suffix), "operation id");
    }
    rejects(
        &FILTER.replace('}', "grant: true, }"),
        "unexpected operation field",
    );
}

#[test]
fn forward_explicit_metadata_once() -> syn::Result<()> {
    let tokens = py_operation::expand(FILTER.parse::<TokenStream>().unwrap(), |group| {
        let [op] = group else {
            panic!("expected exactly one declaration");
        };
        assert_eq!(op.name, "DatasetFilter");
        assert_eq!(op.input, "DatasetRef");
        assert_eq!(op.args, "FilterExpr");
        assert_eq!(op.output, "DatasetRef");
        assert_eq!(op.effects.len(), 1);
        assert_eq!(op.effects[0], "ReadArtifact");
        assert_eq!(op.concurrency, "IndependentInputs");
        assert_eq!(op.backend, "DatasetAdapter");
        let id = &op.id;
        Ok(quote!(#id))
    })?;
    assert_eq!(tokens.to_string(), r#""dataset.filter@1""#);
    Ok(())
}
