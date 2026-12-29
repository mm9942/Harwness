//! Frontend tools and host-bound projection consumer. No ambient authority.
#![forbid(unsafe_code)]

use harw_extension_api::contributors::ToolProvider;
use harw_tools::{
    AdditionalProperties, FunctionToolSpec, JsonSchema, JsonSchemaType as Ty,
    ToolCall, ToolExecutionContext, ToolExecutor, ToolExecutorFuture,
    ToolName, ToolSpec, ToolsError,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

mod admission;
pub mod compiler_owner;
pub mod evidence;
pub mod handoff;
pub use admission::{check_tree, FrontendOwner, Frozen, JobRequest, OwnerFuture, Resolved, Witness};

pub const MAX_NODES: usize = 16;
pub const MAX_ARGUMENT_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault { UnknownTool, Bounds, Shape, EmptyGraph, TooManyNodes }

trait Field { fn schema() -> JsonSchema; }

macro_rules! handles {
    ($($kind:ident = $prefix:literal),+ $(,)?) => {$(
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(try_from = "String")]
        pub struct $kind(String);

        impl TryFrom<String> for $kind {
            type Error = &'static str;

            fn try_from(s: String) -> Result<Self, Self::Error> {
                Self::new(s).map_err(|_| "invalid frontend reference")
            }
        }

        impl $kind {
            pub fn new(s: String) -> Result<Self, Fault> {
                let id = s.strip_prefix($prefix).ok_or(Fault::Shape)?;
                if id.len() != 32 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                    return Err(Fault::Shape);
                }
                Ok(Self(s))
            }

            pub fn as_str(&self) -> &str { &self.0 }
        }

        impl Field for $kind {
            fn schema() -> JsonSchema {
                JsonSchema {
                    schema_type: Some(Ty::String),
                    description: Some(concat!("Scoped ", $prefix, " handle with 32 lowercase hex digits.").into()),
                    ..Default::default()
                }
            }
        }
    )+};
}

handles! {
    Snapshot = "src_", Environment = "env_", ProjectRef = "prj_", Ir = "ir_",
    Bundle = "pkg_", Capture = "cap_", Receipt = "rcpt_", NodeId = "node_",
    ChangeSet = "edit_", View = "view_", Report = "rpt_",
}

macro_rules! choices {
    ($kind:ident { $($item:ident => $wire:literal),+ }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(try_from = "String")]
        pub enum $kind { $(#[serde(rename = $wire)] $item),+ }

        impl TryFrom<String> for $kind {
            type Error = &'static str;
            fn try_from(value: String) -> Result<Self, Self::Error> {
                match value.as_str() {
                    $($wire => Ok(Self::$item),)+
                    _ => Err("unsupported frontend value"),
                }
            }
        }

        impl Field for $kind {
            fn schema() -> JsonSchema {
                JsonSchema {
                    schema_type: Some(Ty::String),
                    enum_values: Some(vec![$($wire.into()),+]),
                    ..Default::default()
                }
            }
        }
    };
}

choices!(Target { App => "app", Site => "site", Tui => "tui" });
choices!(Frame { Phone => "phone", Desktop => "desktop", Terminal => "terminal" });
choices!(Facet { Tree => "tree", Dom => "dom", Screenshot => "screenshot" });
choices!(Tone { Primary => "primary", Muted => "muted", Danger => "danger" });

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum Input<T> { Stored(T), Previous }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect { Freeze, Compile, Render, Read, Derive, Diff }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Concurrency { Serial, PhysicalCompiler, Isolated, Immutable }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Descriptor {
    pub name: &'static str,
    pub input: &'static str,
    pub output: &'static str,
    pub effect: Effect,
    pub concurrency: Concurrency,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Draft { version: u8, nodes: Vec<Node> }

impl Draft {
    pub fn nodes(&self) -> &[Node] { &self.nodes }
}

#[must_use]
pub struct Builder<S>(Result<(Draft, Input<S>), Fault>);

impl<S> Builder<S> {
    pub fn from_handle(value: S) -> Self {
        Self(Ok((Draft { version: 1, nodes: vec![] }, Input::Stored(value))))
    }

    fn push<T>(self, make: impl FnOnce(Input<S>) -> Node) -> Builder<T> {
        Builder(self.0.and_then(|(mut draft, input)| {
            if draft.nodes.len() >= MAX_NODES { return Err(Fault::TooManyNodes); }
            draft.nodes.push(make(input));
            Ok((draft, Input::Previous))
        }))
    }

    pub fn finish(self) -> Result<Draft, Fault> {
        let (draft, _) = self.0?;
        if draft.nodes.is_empty() { return Err(Fault::EmptyGraph); }
        Ok(draft)
    }
}

fn spec(name: &str, description: &str, fields: Vec<(&str, JsonSchema)>) -> ToolSpec {
    let required = fields.iter().map(|(key, _)| (*key).to_owned()).collect();
    let properties = fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(name), description: description.into(), strict: true,
        parameters: JsonSchema {
            schema_type: Some(Ty::Object), properties: Some(properties),
            required: Some(required),
            additional_properties: Some(Box::new(AdditionalProperties::Bool(false))),
            ..Default::default()
        },
    })
}

macro_rules! frontend_operations {
    ($($op:ident / $method:ident ($src:ident : $in:ident $(, $arg:ident : $ty:ident)*)
        -> $out:ident [$effect:ident, $lane:ident] $summary:literal;)+) => {
        #[derive(Clone, Debug, PartialEq, Eq, Serialize)]
        #[serde(tag = "op", rename_all = "snake_case")]
        pub enum Node {
            $($op { $src: Input<$in>, $($arg: $ty,)* }),+
        }

        impl Node {
            pub fn descriptor(&self) -> Descriptor {
                match self { $(Self::$op { .. } => $op::DESCRIPTOR,)+ }
            }
        }

        $(
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct $op { $src: $in, $($arg: $ty,)* }

            impl $op {
                const DESCRIPTOR: Descriptor = Descriptor {
                    name: concat!("frontend.", stringify!($method)),
                    input: stringify!($in), output: stringify!($out),
                    effect: Effect::$effect, concurrency: Concurrency::$lane,
                };

                fn spec() -> ToolSpec {
                    spec(Self::DESCRIPTOR.name, $summary, vec![
                        (stringify!($src), <$in as Field>::schema()),
                        $((stringify!($arg), <$ty as Field>::schema()),)*
                    ])
                }

                fn draft(self) -> Result<Draft, Fault> {
                    Builder::from_handle(self.$src).$method($(self.$arg),*).finish()
                }
            }

            impl Builder<$in> {
                pub fn $method(self, $($arg: $ty),*) -> Builder<$out> {
                    self.push(|$src| Node::$op { $src, $($arg,)* })
                }
            }
        )+

        impl Draft {
            // Trusted UI may expand one next step after an authorized receipt.
            // Resolution is mechanical. The owner checks predecessor provenance
            // and admits the resulting one-node draft separately.
            pub fn step(&self, index: usize, prior: Option<&Product>) -> Result<Self, Fault> {
                match self.nodes.get(index).ok_or(Fault::Bounds)? {
                    $(Node::$op { $src, $($arg,)* } => {
                        let source = match ($src, prior) {
                            (Input::Stored(s), None) if index == 0 => s.clone(),
                            (Input::Previous, Some(Product::$in(s))) if index > 0 => s.clone(),
                            _ => return Err(Fault::Shape),
                        };
                        Builder::from_handle(source).$method($($arg.clone()),*).finish()
                    }),+
                }
            }
        }

        pub const CATALOG: &[Descriptor] = &[$($op::DESCRIPTOR),+];

        pub fn specs() -> Vec<ToolSpec> { vec![$($op::spec()),+] }

        pub fn decode(name: &str, bytes: &[u8]) -> Result<Draft, Fault> {
            if bytes.len() > MAX_ARGUMENT_BYTES { return Err(Fault::Bounds); }
            if bytes.iter().copied().find(|c| !c.is_ascii_whitespace()) != Some(b'{') {
                return Err(Fault::Shape);
            }
            $(
                if name == $op::DESCRIPTOR.name {
                    return serde_json::from_slice::<$op>(bytes)
                        .map_err(|_| Fault::Shape)?.draft();
                }
            )+
            Err(Fault::UnknownTool)
        }
    };
}

frontend_operations! {
    Project / project(source: Snapshot, environment: Environment, target: Target)
        -> ProjectRef [Freeze, Serial] "Freeze an approved source snapshot and immutable environment.";
    Parse / parse(project: ProjectRef)
        -> Ir [Compile, PhysicalCompiler] "Request checked IR for a frozen project.";
    Build / build(ir: Ir)
        -> Bundle [Compile, PhysicalCompiler] "Request a bundle from checked IR.";
    Render / render(bundle: Bundle, frame: Frame)
        -> Capture [Render, Isolated] "Capture an existing bundle in one isolated frame.";
    Preview / preview(capture: Capture)
        -> View [Read, Immutable] "Read a redacted static preview of a completed capture.";
    Inspect / inspect(capture: Capture, facet: Facet)
        -> Report [Read, Immutable] "Read one bounded evidence projection.";
    Diagnostics / diagnostics(receipt: Receipt)
        -> Report [Read, Immutable] "Read redacted diagnostics for an existing receipt.";
    Style / style(ir: Ir, node: NodeId, tone: Tone)
        -> Ir [Derive, PhysicalCompiler] "Propose a tone change in a new IR revision.";
    Patch / patch(ir: Ir, changes: ChangeSet)
        -> Ir [Derive, PhysicalCompiler] "Apply a scoped structural change set to a new IR revision.";
    Compare / compare(capture: Capture, baseline: Capture, facet: Facet)
        -> Report [Diff, Isolated] "Compare like captures within one project and scope.";
}

// ToolCall already contains a Value. Bound the flat shape before re-encoding.
// Raw transport must reject duplicate keys and oversize inputs before Value.
pub fn from_call(call: &ToolCall) -> Result<Draft, Fault> {
    let args = call.arguments.as_object().ok_or(Fault::Shape)?;
    if args.len() > 3 || args.iter().any(|(key, value)| {
        key.len() > 16 || value.as_str().is_none_or(|s| s.len() > 48)
    }) {
        return Err(Fault::Bounds);
    }
    let bytes = serde_json::to_vec(args).map_err(|_| Fault::Shape)?;
    decode(call.name.as_str(), &bytes)
}

pub struct FrontendProvider {
    port: Arc<dyn FrontendOwner>,
    enabled: Vec<&'static str>,
}

impl FrontendProvider {
    pub fn new(port: Arc<dyn FrontendOwner>, allowed: impl Fn(&Descriptor) -> bool) -> Self {
        let enabled = CATALOG.iter().filter(|d| allowed(d)).map(|d| d.name).collect();
        Self { port, enabled }
    }

    pub fn execute_step<'a>(&'a self, ctx: &'a ToolExecutionContext,
        id: &'a harw_types::ToolCallId, draft: Draft) -> ToolExecutorFuture<'a>
    {
        Box::pin(async move {
            let [step] = draft.nodes() else {
                return Ok(harw_tools::ToolOutput::error("frontend.v1/Shape"));
            };
            if !self.enabled.contains(&step.descriptor().name) {
                return Ok(harw_tools::ToolOutput::error("frontend.v1/Unavailable"));
            }
            admission::route(self.port.as_ref(), ctx, id, draft).await
        })
    }
}

struct Executor { name: &'static str, port: Arc<dyn FrontendOwner> }

impl ToolProvider for FrontendProvider {
    fn tools(&self) -> Vec<ToolSpec> {
        specs().into_iter().filter(|s| self.enabled.contains(&s.name())).collect()
    }

    fn executor(&self, name: &ToolName) -> Option<Arc<dyn ToolExecutor>> {
        let name = self.enabled.iter().copied().find(|s| *s == name.as_str())?;
        Some(Arc::new(Executor { name, port: self.port.clone() }))
    }
}

impl ToolExecutor for Executor {
    fn execute<'a>(&'a self, ctx: &'a ToolExecutionContext, call: &'a ToolCall)
        -> ToolExecutorFuture<'a>
    {
        Box::pin(async move {
            let checked = if self.name == call.name.as_str() {
                from_call(call)
            } else {
                Err(Fault::UnknownTool)
            };
            let draft = checked.map_err(|e| ToolsError::InvalidArguments {
                name: self.name.into(), reason: format!("frontend.v1/{e:?}"),
            })?;
            admission::route(self.port.as_ref(), ctx, &call.id, draft).await
        })
    }
}

// Trusted internal records. Never deserialize these from a model or page.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Product {
    Snapshot(Snapshot), ProjectRef(ProjectRef), Ir(Ir), Bundle(Bundle), Capture(Capture),
    Receipt(Receipt),
    View(View), Report { handle: Report, summary: Summary },
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Summary {
    Inspection { facet: Facet, records: u16, truncated: bool },
    Difference { facet: Facet, changed: u32, total: u32 },
    Diagnostics { errors: u16, warnings: u16, first: Option<Diagnostic>,
        first_line: Option<u32>, truncated: bool },
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Response {
    Pending { receipt: Receipt },
    Complete { receipt: Receipt, product: Product },
    Failed { receipt: Receipt, code: Diagnostic },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Diagnostic {
    Unavailable, StaleRevision, IncompatibleFrame, IncompatibleEvidence,
    BudgetExceeded, SandboxUnavailable, UnsupportedFeature, Reconcile,
}

pub struct Blob {
    pub digest: harw_types::ContentDigest,
    pub bytes: u64,
}

pub enum Evidence {
    Visual { screenshot_png: Blob, redacted_dom: Blob, semantic_tree: Blob },
    Terminal { cells: Blob, semantic_tree: Blob },
}

pub struct CaptureRecord {
    pub receipt: Receipt,
    pub bundle: Bundle,
    pub environment: Environment,
    pub target: Target,
    pub frame: Frame,
    pub evidence: Evidence,
    // Points to the sealed scope, approval, execution and artifact lineage.
    pub provenance: harw_types::ContentDigest,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    const IR: &str = "ir_0123456789abcdef0123456789abcdef";

    #[test]
    fn catalog_is_closed_and_unique() {
        let names: BTreeSet<_> = CATALOG.iter().map(|d| d.name).collect();
        assert_eq!(names.len(), 10);
        assert_eq!(CATALOG.len(), names.len());
        let tools = specs();
        assert_eq!(tools.len(), names.len());
        for ToolSpec::Function(tool) in tools {
            assert!(names.contains(tool.name.as_str()));
            assert!(tool.strict);
            let schema = tool.parameters;
            assert_eq!(schema.additional_properties, Some(Box::new(AdditionalProperties::Bool(false))));
            let keys: BTreeSet<_> = schema.properties.unwrap_or_default().into_keys().collect();
            assert!(!keys.is_empty());
            assert_eq!(keys, schema.required.unwrap_or_default().into_iter().collect());
        }
    }

    #[test]
    fn typed_and_wire_match() -> Result<(), Fault> {
        let typed = Builder::from_handle(Ir::new(IR.into())?).build().finish()?;
        let wire = decode("frontend.build", br#"{"ir":"ir_0123456789abcdef0123456789abcdef"}"#)?;
        assert_eq!(typed, wire);
        assert_eq!(typed.nodes()[0].descriptor().concurrency, Concurrency::PhysicalCompiler);
        Ok(())
    }

    #[test]
    fn invalid_arguments_are_closed() {
        for raw in [
            r#"{"ir":"../../x"}"#,
            r#"{"ir":"pkg_0123456789abcdef0123456789abcdef"}"#,
            r#"{"ir":"ir_0123456789abcdef0123456789abcdef","shell":"x"}"#,
            r#"{"ir":"ir_0123456789abcdef0123456789abcdef","ir":"ir_0123456789abcdef0123456789abcdef"}"#,
            r#"["ir_0123456789abcdef0123456789abcdef"]"#,
        ] {
            assert_eq!(decode("frontend.build", raw.as_bytes()), Err(Fault::Shape));
        }
        assert_eq!(decode("frontend.render", br#"{"bundle":"pkg_0123456789abcdef0123456789abcdef","frame":{"phone":null}}"#), Err(Fault::Shape));
        assert_eq!(decode("frontend.eval", b"{}"), Err(Fault::UnknownTool));
        assert_eq!(decode("frontend.build", &[0; MAX_ARGUMENT_BYTES + 1]), Err(Fault::Bounds));
    }

    #[test]
    fn builder_rejects_empty_and_overlong_graphs() -> Result<(), Fault> {
        let ir = Ir::new(IR.into())?;
        let change = ChangeSet::new("edit_0123456789abcdef0123456789abcdef".into())?;
        assert_eq!(Builder::from_handle(ir.clone()).finish(), Err(Fault::EmptyGraph));
        let mut b = Builder::from_handle(ir);
        for _ in 0..=MAX_NODES { b = b.patch(change.clone()); }
        assert_eq!(b.finish(), Err(Fault::TooManyNodes));
        Ok(())
    }

    #[test]
    fn visual_plan_consumes_previous_output() -> Result<(), Fault> {
        let draft = Builder::from_handle(Ir::new(IR.into())?)
            .build().render(Frame::Phone).inspect(Facet::Tree).finish()?;
        let prior = Product::Bundle(Bundle::new("pkg_0123456789abcdef0123456789abcdef".into())?);
        assert!(draft.step(1, Some(&prior)).is_ok());
        assert_eq!(draft.step(2, Some(&prior)), Err(Fault::Shape));
        assert!(matches!(draft.nodes(), [
            Node::Build { ir: Input::Stored(_) },
            Node::Render { bundle: Input::Previous, frame: Frame::Phone },
            Node::Inspect { capture: Input::Previous, facet: Facet::Tree }
        ]));
        Ok(())
    }
}
