//! Pure plan model for structured Python work (S8, package R).
//!
//! # Responsibility
//! This crate describes *what* a Python plan is: a versioned graph of typed
//! operations, a strict decoder, a bounded validator and a canonical digest.
//! It does not run Python, open files, reach a network or start a job, and it
//! has no clock and no async runtime.
//!
//! # No authority
//! No type here grants anything. [`CheckedDraft`] means "well formed under
//! this catalog and these limits". [`FrozenPlan`] means "well formed, and
//! bound to exactly these resolved identities". Neither says that a person
//! approved the plan or that a caller may run it. Approval, scope and current
//! rights are checked by the host, again at dispatch. A [`FileRef`] is a
//! *request* for a workspace-relative path, not a handle; an effect in an
//! [`EffectTemplate`] is a declaration, not a permission. The digest and size in
//! an [`ArtifactRef`] are claims of the draft; the host compares every entry of
//! [`CheckedDraft::requested_artifacts`] with its store.
//!
//! Both types can only be obtained from [`validate()`] and [`freeze`]. They have
//! no `Deserialize`:
//!
//! ```compile_fail,E0277
//! let _: harw_python_core::CheckedDraft = serde_json::from_str("{}").unwrap();
//! ```
//! ```compile_fail,E0277
//! let _: harw_python_core::FrozenPlan = serde_json::from_str("{}").unwrap();
//! ```
//!
//! # Flow
//! ```text
//! bytes --decode_draft--> PyPlanDraft --validate--> CheckedDraft --freeze--> FrozenPlan
//! Rust builder ---------> PyPlanDraft --^            (catalog,     (ResolvedBindings)
//!                                                     bounds)
//! ```
//! Model input and Rust callers share the same [`PyPlanDraft`], so equal plans
//! get equal digests. To reload a stored plan, keep its draft and its
//! [`ResolvedBindings`], run [`validate()`] and [`freeze`] again and compare with
//! [`FrozenPlan::ensure_digest`]. A stored digest is never trusted by itself.
//!
//! # Output policy
//! [`PlanOutput::replace_existing`] is what the draft asks for;
//! [`ResolvedBindings::outputs`] holds the [`TargetState`] of every output path
//! as the host saw it. Both are part of the digest. [`freeze`] refuses an
//! existing target that the draft does not ask to replace. The state is a claim
//! about an earlier moment: the host has to check it again directly before it
//! publishes the file.
//!
//! # Wire contract, schema version 1
//! All enums are tagged from the outside (`{"step": "table"}`), so exactly one
//! variant is present. Structs are objects with named fields, never lists.
//! Unknown fields, unknown variants, duplicate fields and duplicate map keys are
//! errors.
//!
//! ```json
//! {
//!   "schema_version": 1,
//!   "requested_env": "analysis@rev3",
//!   "nodes": [
//!     {"id": "table", "operation": "dataset.load_csv@1",
//!      "inputs": {"source": {"file": "orders.csv"}}},
//!     {"id": "paid", "operation": "dataset.filter@1",
//!      "inputs": {"data": {"step": "table"}},
//!      "args": {"predicate": {"expr": {"eq": {
//!        "left": {"column": "status"}, "right": {"literal": {"text": "paid"}}}}}}}
//!   ],
//!   "outputs": [{"step": "summary", "target": "summary.csv"}],
//!   "requested_bounds": {"wall_time_ms": 60000, "cpu_time_ms": 60000,
//!     "memory_bytes": 268435456, "output_bytes": 1048576,
//!     "max_processes": 1, "max_parallel_steps": 1}
//! }
//! ```
//! (The example is shortened; the steps `summary` and its export are left out.)
//!
//! - `inputs`, `args` and `depends_on` may be omitted when empty.
//! - `replace_existing` of an output may be omitted and then means `false`.
//! - [`ValueRef`]: `literal`, `file`, `artifact`, `step` or `live`. Live object
//!   references decode, but schema version 1 has no operation that may take
//!   one, so [`validate()`] refuses them.
//! - [`Literal`]: `bool`, `int` (64 bit), `text` or `float`. A float is decimal
//!   **text** (`{"float": "0.1"}`), because a JSON number may be read back one
//!   bit off and would then change the digest. There is no null literal; use
//!   [`Expr::IsNull`].
//! - [`Expr`] is data. Nothing in this crate or in a backend may evaluate it as
//!   source text.
//! - Names compare byte for byte, and paths are not Unicode-normalized. Output
//!   paths are stricter: an output may not equal another output or an input file
//!   when case is ignored, and may not lie above or below one.
//!
//! # Digest
//! [`PlanDigest`] covers the whole draft, the full contract of every used
//! operation and all resolved bindings, in a length-prefixed encoding under its
//! own domain (see the `digest` module). The order of `nodes`, `outputs`,
//! `depends_on`, map keys and egress targets does not matter; execution follows
//! the graph ([`CheckedDraft::execution_order`]). The order inside expressions
//! and column lists does matter. Step ids are part of the plan.
//!
//! # For operation catalogs
//! Implement [`OperationCatalog`] or collect contracts with
//! [`assemble_catalog`], which refuses an operation version that appears twice.
//! An [`OperationContract`] is what the validator needs to know about one
//! operation version. A published contract never changes: a change needs a new
//! operation version. [`OperationContract::new`] has no defaults for effects and
//! concurrency and refuses a contract that hides an effect its own types imply.
//!
//! - **Argument schema.** The schema is closed: [`InputSpec`] with [`ValueType`],
//!   [`ArgSpec`] with [`ArgType`]. A declaration takes the type from
//!   [`PlanArg::TYPE`]; a Rust type without [`PlanArg`] does not compile. A schema
//!   for a model is rendered from the contract, never written a second time.
//! - **Decoding.** [`decode_draft`] fixes the wire form and [`validate()`] refuses
//!   unknown, missing and wrongly typed parameters. After that an operation reads
//!   its own arguments with [`PyNode::arg`], which converts nothing. No operation
//!   brings its own parser.
//! - **Dispatch key.** It is the [`OperationId`], name and version together, and
//!   the key of [`ResolvedBindings::adapters`]. There is no second key. This
//!   crate has no hook that executes anything.
//!
//! ```
//! use harw_python_core::{
//!     ArgName, ArgSpec, ConcurrencyContract, EffectKind, EffectTemplate, Expr, InputSpec,
//!     OperationContract, PlanArg, PyError, ValueType,
//! };
//!
//! let filter = OperationContract::new(
//!     "dataset.filter@1".parse()?,
//!     [InputSpec {
//!         name: ArgName::try_new("data")?,
//!         accepts: [ValueType::Dataset].into(),
//!         required: true,
//!     }],
//!     [ArgSpec {
//!         name: ArgName::try_new("predicate")?,
//!         ty: Expr::TYPE,
//!         required: true,
//!     }],
//!     ValueType::Dataset,
//!     EffectTemplate::new([EffectKind::ReadArtifact]),
//!     ConcurrencyContract::IndependentInputs,
//! )?;
//! assert_eq!(filter.id().to_string(), "dataset.filter@1");
//! # Ok::<(), PyError>(())
//! ```
//!
//! # First-party operations
//!
//! [`Catalog::first_party`] describes `dataset.load_csv`, `dataset.filter`,
//! `dataset.group_sum` and `dataset.export_csv`, each in version 1. [`PyPlan`]
//! builds plans from them; the result is an ordinary draft.
//!
//! ```
//! use harw_python_core::{EnvRevisionId, FileRef, PyError, PyPlan, ResourceBounds, col, sum};
//!
//! fn paid_per_customer(bounds: ResourceBounds) -> Result<(), PyError> {
//!     let draft = PyPlan::builder(EnvRevisionId::try_new("analysis@rev3")?, bounds)
//!         .dataset(FileRef::try_new("orders.csv")?)
//!         .filter(col("status").eq("paid"))
//!         .group_by(["customer"])
//!         .aggregate(sum("amount"))
//!         .export_csv(FileRef::try_new("summary.csv")?)
//!         .build()?;
//!     assert_eq!(draft.nodes.len(), 4);
//!     Ok(())
//! }
//! ```

// Lets generated code name this crate by path, also inside the crate itself.
extern crate self as harw_python_core;

mod builder;
mod digest;
mod expr;
mod ids;
mod ir;
mod operation;
mod validate;
mod value;

pub use builder::{Builder, Dataset, Empty, Exported, Grouped, PyPlan};
pub use digest::{
    AdapterIdentity, EgressTarget, FrozenPlan, MAX_EGRESS_TARGETS, NetworkScope, ResolvedBindings,
    ResolvedEnv, ResolvedFile, TargetState, freeze,
};
pub use expr::{Col, IntoLiteral, Predicate, Sum, col, sum};
pub use ids::{
    AdapterId, ArgName, ArtifactId, ColumnName, EnvRevisionId, FileRef, HostName, IdKind,
    InvalidId, InvalidIdResult, LiveObjectId, MediaType, OperationId, OperationName, PlanDigest,
    PlanId, StepId,
};
pub use ir::{
    ArgSpec, ArgType, ConcurrencyContract, EffectKind, EffectTemplate, ExecutionBounds,
    GraphBounds, InputSpec, OperationCatalog, OperationContract, PlanArg, PlanOutput, PyNode,
    PyPlanDraft, ResourceBounds, SchemaVersion, assemble_catalog, decode_draft,
};
pub use operation::{
    AdapterRegistration, Catalog, ExportCsv, Filter, GroupSum, LoadCsv, OperationDescriptor,
    ReviewAdapterFor, ReviewOperation, first_party_descriptors_adapters as first_party_registrations,
    may_overlap,
    schema_definitions,
};
pub use validate::{CheckedDraft, MAX_EXPRESSION_DEPTH, validate};
pub use value::{
    ArgValue, ArtifactRef, Expr, FiniteF64, Literal, MAX_FLOAT_TEXT, ScalarType, ValueRef,
    ValueType,
};

/// Why a plan, a contract or a binding was refused.
///
/// Messages carry only validated names or text escaped by
/// `harw-untrusted-text`, so they are safe to show on a terminal.
#[derive(Debug, Clone, PartialEq, Eq, harw_macros::HarwError)]
pub enum PyError {
    /// The bytes are not a draft of the expected shape.
    #[msg("the plan does not decode (line {line}, column {column}): {detail}")]
    Decode {
        /// Line of the problem, starting at 1.
        line: usize,
        /// Column of the problem.
        column: usize,
        /// Escaped and shortened parser message.
        detail: String,
    },
    /// The draft names a schema version this crate does not know.
    #[msg("plan schema version {found} is not supported")]
    UnsupportedSchemaVersion {
        /// The version in the document.
        found: u64,
    },
    /// An identifier breaks its rule.
    #[from]
    InvalidId(InvalidId),
    /// A number is not finite or not plain decimal text.
    #[msg("a float must be finite decimal text")]
    InvalidNumber,
    /// The plan has no steps.
    #[msg("the plan has no steps")]
    EmptyPlan,
    /// A structural limit is exceeded.
    #[msg("the plan exceeds the limit for {what}: {limit}")]
    LimitExceeded {
        /// Which limit.
        what: &'static str,
        /// The configured maximum.
        limit: u64,
    },
    /// Two steps share one id.
    #[msg("step `{step}` is defined twice")]
    DuplicateStep {
        /// The repeated id.
        step: StepId,
    },
    /// The catalog has no such operation version.
    #[msg("step `{step}` uses the unknown operation `{operation}`")]
    UnknownOperation {
        /// The step.
        step: StepId,
        /// The unknown operation.
        operation: OperationId,
    },
    /// The catalog answered with the contract of another operation.
    #[msg("the catalog returned the wrong contract for `{operation}`")]
    CatalogMismatch {
        /// The operation that was asked for.
        operation: OperationId,
    },
    /// Two catalogs or declarations define the same operation version.
    #[msg("operation `{operation}` is declared twice")]
    DuplicateOperation {
        /// The repeated operation.
        operation: OperationId,
    },
    /// A contract contradicts itself.
    #[msg("the contract of `{operation}` is invalid: {reason}")]
    InvalidContract {
        /// The operation.
        operation: OperationId,
        /// What is wrong.
        reason: &'static str,
    },
    /// An input or argument is set twice while a step is built.
    #[msg("parameter `{name}` of step `{step}` is set twice")]
    DuplicateParameter {
        /// The step.
        step: StepId,
        /// The repeated name.
        name: ArgName,
    },
    /// The step passes an input or argument the operation does not have.
    #[msg("step `{step}` has the unknown parameter `{name}`")]
    UnknownParameter {
        /// The step.
        step: StepId,
        /// The unknown name.
        name: ArgName,
    },
    /// The step lacks a required input or argument.
    #[msg("step `{step}` lacks the required parameter `{name}`")]
    MissingParameter {
        /// The step.
        step: StepId,
        /// The missing name.
        name: ArgName,
    },
    /// A step reference points nowhere.
    #[msg("step `{step}` refers to the missing step `{missing}`")]
    MissingStep {
        /// The referring step.
        step: StepId,
        /// The step that does not exist.
        missing: StepId,
    },
    /// An input or argument has the wrong type.
    #[msg("parameter `{name}` of step `{step}` has the wrong type")]
    TypeMismatch {
        /// The step.
        step: StepId,
        /// The parameter.
        name: ArgName,
    },
    /// An expression is not a valid predicate.
    #[msg("the expression in `{name}` of step `{step}` is invalid: {reason}")]
    InvalidExpression {
        /// The step.
        step: StepId,
        /// The argument.
        name: ArgName,
        /// What is wrong.
        reason: &'static str,
    },
    /// Live objects are not available to this schema version.
    #[msg("step `{step}` refers to a live object, which this plan version does not support")]
    LiveObjectRefused {
        /// The step.
        step: StepId,
    },
    /// Two inputs claim different content for one artifact version.
    #[msg("step `{step}` claims other content for a version of artifact `{artifact}`")]
    ArtifactConflict {
        /// The step with the second claim.
        step: StepId,
        /// The artifact.
        artifact: ArtifactId,
    },
    /// The graph has a cycle.
    #[msg("the plan has a dependency cycle through step `{step}`")]
    Cycle {
        /// One step on or behind the cycle.
        step: StepId,
    },
    /// The plan declares no output.
    #[msg("the plan declares no output")]
    NoOutputs,
    /// An output names a step that does not exist.
    #[msg("an output refers to the missing step `{step}`")]
    MissingOutputStep {
        /// The missing step.
        step: StepId,
    },
    /// An output names a step that does not produce an artifact.
    #[msg("step `{step}` does not produce an artifact and cannot be an output")]
    OutputNotArtifact {
        /// The step.
        step: StepId,
    },
    /// One step is listed as output twice.
    #[msg("step `{step}` is listed as an output twice")]
    DuplicateOutputStep {
        /// The step.
        step: StepId,
    },
    /// An output path collides with another output or with an input file. Case
    /// is ignored, and a file cannot lie below another file.
    #[msg("the output path `{target}` collides with another output or an input file")]
    OutputConflict {
        /// The colliding path.
        target: FileRef,
    },
    /// A step writes an artifact that nobody uses or lists as output.
    #[msg("step `{step}` produces an artifact that is neither used nor an output")]
    UnusedArtifact {
        /// The step.
        step: StepId,
    },
    /// The requested resources exceed what the host allows.
    #[msg("the requested {what} ({requested}) exceeds the allowed {allowed}")]
    ResourceExceeded {
        /// Which resource.
        what: &'static str,
        /// The value in the draft.
        requested: u64,
        /// The host's maximum.
        allowed: u64,
    },
    /// The resolved environment is not the requested one.
    #[msg("the plan asks for environment `{requested}`, resolved was `{resolved}`")]
    EnvironmentMismatch {
        /// Named in the draft.
        requested: EnvRevisionId,
        /// Named in the bindings.
        resolved: EnvRevisionId,
    },
    /// No adapter was resolved for a used operation.
    #[msg("no adapter is bound for operation `{operation}`")]
    MissingAdapter {
        /// The operation.
        operation: OperationId,
    },
    /// An adapter is bound for an operation the plan does not use.
    #[msg("an adapter is bound for the unused operation `{operation}`")]
    UnexpectedAdapter {
        /// The operation.
        operation: OperationId,
    },
    /// No content was resolved for a requested file.
    #[msg("no content is bound for input file `{file}`")]
    MissingFile {
        /// The file.
        file: FileRef,
    },
    /// A file is bound that the plan does not read.
    #[msg("content is bound for `{file}`, which the plan does not read")]
    UnexpectedFile {
        /// The file.
        file: FileRef,
    },
    /// The state of an output path was not resolved.
    #[msg("no state is bound for output `{target}`")]
    MissingTargetState {
        /// The output path.
        target: FileRef,
    },
    /// A state is bound for a path the plan does not write.
    #[msg("a state is bound for `{target}`, which the plan does not write")]
    UnexpectedTargetState {
        /// The path.
        target: FileRef,
    },
    /// An output path exists and the draft does not ask to replace it.
    #[msg("the output `{target}` exists and the plan does not ask to replace it")]
    ReplaceNotRequested {
        /// The output path.
        target: FileRef,
    },
    /// Egress is bound without a target.
    #[msg("a network scope with egress needs at least one target")]
    EmptyEgress,
    /// Egress is bound although no operation declares network use.
    #[msg("network egress is bound, but no operation in the plan declares it")]
    UndeclaredNetwork,
    /// The recomputed digest is not the expected one.
    #[msg("the plan digest does not match")]
    DigestMismatch,
}
