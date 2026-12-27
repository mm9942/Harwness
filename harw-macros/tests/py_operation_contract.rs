//! Parse the production expansion as Rust syntax without a dependency from
//! harw-macros back to harw-python-core. The core owns typed and wire parity.

include!("../src/py_operation.rs");

// Resolve the public entry point as well as inspecting its private expansion.
use harw_macros::py_operation as _;
use proc_macro2::TokenStream;
use quote::{ToTokens, quote};

const CSV: &str = r#"fn first_party_descriptors;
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
},"#;

fn rejects(source: &str, diagnostic: &str) {
    let error = py_operation::expand(source.parse().unwrap()).unwrap_err();
    assert!(error.to_string().contains(diagnostic), "{error}");
}

#[test]
fn reject_duplicate_operation_ids_in_declaration() {
    rejects(
        &CSV.replace("dataset.filter@1", "dataset.load_csv@1"),
        "duplicate operation id",
    );
}

#[test]
fn reject_duplicate_names() {
    for name in ["LoadCsv", "r#LoadCsv"] {
        rejects(&CSV.replace("Filter", name), "duplicate operation name");
    }
}

#[test]
fn reject_missing_effects_and_concurrency() {
    rejects(&CSV.replace("effects: [ReadFile],", ""), "expected field effects");
    rejects(&CSV.replace("[ReadFile]", "[]"), "explicit effect");
    rejects(
        &CSV.replace("concurrency: IndependentInputs,", ""),
        "expected field concurrency",
    );
    rejects(&CSV.replace("IndependentInputs", "ParallelSafe"), "expected one of");
    rejects(&CSV.replace("ReadFile", "Grant"), "expected one of");
}

#[test]
fn reject_duplicate_effects_before_lowering() {
    for repeated in ["ReadArtifact", "r#ReadArtifact"] {
        rejects(
            &CSV.replace("[ReadArtifact]", &format!("[ReadArtifact, {repeated}]")),
            "duplicate effect",
        );
    }
}

#[test]
fn reject_contradictory_effects() {
    rejects(&CSV.replace("[ReadFile]", "[Network]"), "requires ReadFile");
    rejects(
        &CSV.replace("[ReadArtifact]", "[ReadFile]"),
        "requires ReadArtifact",
    );
    rejects(&CSV.replace(", WriteArtifact", ""), "requires WriteArtifact");
}

#[test]
fn reject_unsupported_argument_schema() {
    for ty in ["Vec<Value>", "serde_json::Value", "Value", "JsonValue", "r#Value"] {
        rejects(&CSV.replace("Expr", ty), "unsupported argument schema");
    }
    rejects(&CSV.replace("source: File", "source: Live"), "expected one of");
}

#[test]
fn reject_invalid_ids_and_extra_fields() {
    for id in [
        "dataset.filter",
        "dataset.filter@0",
        "dataset.filter@01",
        "dataset.filter@+1",
        "dataset.filter@4294967296",
        "filter@1",
        "Dataset.filter@1",
        "dataset..filter@1",
    ] {
        rejects(&CSV.replace("dataset.filter@1", id), "operation id");
    }
    rejects(
        &CSV.replace("Serial,", "Serial, grant: true,"),
        "unexpected operation field",
    );
}

#[test]
fn reject_duplicate_parameters_and_empty_group() {
    rejects("fn descriptors;", "expected at least one operation");
    rejects(&CSV.replace("predicate: Expr", "r#data: Expr"), "duplicate parameter");
    rejects(&CSV.replace("column: ColumnName", "by: ColumnName"), "duplicate parameter");
}

// Inspect concrete signatures and emitted constructor expressions. Normalize
// whitespace and joint punctuation by rendering both sides with quote.
fn contains(tokens: &TokenStream, fragment: TokenStream) {
    assert!(
        tokens.to_string().contains(&fragment.to_string()),
        "missing {fragment}"
    );
}

#[test]
fn emit_first_party_catalog_and_builder_nodes() -> syn::Result<()> {
    let tokens = py_operation::expand(CSV.parse().unwrap())?;
    let file: syn::File = syn::parse2(tokens.clone())?;
    let mut signatures = Vec::new();
    for item in &file.items {
        let syn::Item::Impl(block) = item else {
            continue;
        };
        for method in &block.items {
            if let syn::ImplItem::Fn(method) = method
                && method.sig.ident == "node"
            {
                signatures.push((
                    block.self_ty.to_token_stream().to_string(),
                    method.sig.inputs.to_token_stream().to_string(),
                ));
            }
        }
    }
    let step = quote!(::harw_python_core::StepId);
    let expected = [
        ("LoadCsv", quote!(source: ::harw_python_core::FileRef,)),
        ("Filter", quote!(data: #step, predicate: Expr,)),
        ("GroupSum", quote!(data: #step, by: Vec<ColumnName>, column: ColumnName,)),
        ("ExportCsv", quote!(data: #step,)),
    ];
    assert_eq!(signatures.len(), expected.len());
    for ((name, signature), (operation, params)) in signatures.iter().zip(expected) {
        assert_eq!(name, operation);
        assert_eq!(signature, &quote!(__step: #step, #params).to_string());
    }
    contains(&tokens, quote!(fn first_party_descriptors()));
    contains(
        &tokens,
        quote!([
            LoadCsv::descriptor()?,
            Filter::descriptor()?,
            GroupSum::descriptor()?,
            ExportCsv::descriptor()?
        ]),
    );
    Ok(())
}

#[test]
fn emit_schema_and_values_from_the_same_fields() -> syn::Result<()> {
    let tokens = py_operation::expand(CSV.parse().unwrap())?;
    let core = quote!(::harw_python_core);
    contains(&tokens, quote!(#core::ValueRef::File(source)));
    contains(&tokens, quote!(#core::ValueRef::Step(data)));
    contains(&tokens, quote!(<Expr as #core::PlanArg>::TYPE));
    contains(&tokens, quote!(<Vec<ColumnName> as #core::PlanArg>::TYPE));
    contains(&tokens, quote!(.with_arg(#core::ArgName::try_new("predicate")?, predicate)?));
    contains(&tokens, quote!(#core::ConcurrencyContract::Serial));
    contains(
        &tokens,
        quote!([#core::EffectKind::ReadArtifact, #core::EffectKind::WriteArtifact]),
    );
    contains(&tokens, quote!(#core::PyNode::new(__step, Self::ID.parse()?)));
    contains(&tokens, quote!(#core::OperationContract::new));
    Ok(())
}
