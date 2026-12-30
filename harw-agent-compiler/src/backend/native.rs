//! Backend B (`--native`): a generated crate plus `cargo build --release`.
//!
//! [`native_crate`] is pure and deterministic (golden-tested); everything
//! with side effects (finding sources and cargo, writing the crate into the
//! cache, running cargo) is in [`NativeBackend`].

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use harw_agent_artifact::{Artifact, ArtifactDigest, Bundle, TransportProfile};
use serde::Serialize;

use crate::env::{CompilerEnv, HARW_VERSION};
use crate::error::CompileError;

/// Crate-relative path of the embedded artifact.
pub const NATIVE_ARTIFACT_FILE: &str = "agent.harwa";

mod command_evidence;
pub use command_evidence::prepare_command_evidence_product;
mod local_history;
pub use local_history::{LocalHistoryKind,prepare_local_history_product};

/// What the generated crate links.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum NativeFlavor {
    /// A slim agent binary: `harw-agent-runner` with only the needed
    /// interface and tool-provider features.
    Runner,
    /// A complete, personalized harw: `harw-cli` with its default features
    /// and the user-interface agent baked in as the fixed root
    /// (`harw_cli::run_with_embedded_uia`). Chosen for a
    /// `role = "user-interface"` target.
    Harw,
}

/// Input of the code generator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeSpec {
    /// What the crate links.
    pub flavor: NativeFlavor,
    /// Binary name (`[binary].name`).
    pub binary: String,
    /// Definition ID (for the header comment).
    pub definition_id: String,
    /// [`NativeFlavor::Harw`] only: the name of the personalized harw's own
    /// home (`~/.<name>`, `<project>/.<name>`).
    pub home_name: Option<String>,
    /// Definition version (the crate version).
    pub version: String,
    /// The harw source checkout (path dependencies).
    pub harw_src: PathBuf,
    /// Runner features: interfaces plus tool providers.
    pub features: BTreeSet<String>,
    /// Deployment-selected transport profile, if the bundle declares one.
    pub transport: Option<TransportProfile>,
    /// The artifact bytes.
    pub artifact: Vec<u8>,
}

/// The generated files, crate-relative, in a fixed order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeCrate {
    /// Package name.
    pub package: String,
    /// `(path, bytes)`.
    pub files: Vec<(String, Vec<u8>)>,
}

impl NativeCrate {
    /// A generated file's text (`Cargo.toml`, `src/main.rs`).
    #[must_use]
    pub fn text(&self, path: &str) -> Option<String> {
        self.files
            .iter()
            .find(|(candidate, _)| candidate == path)
            .map(|(_, bytes)| String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Package name of a generated runner crate: `harw-agent-<binary>` (a
/// personalized harw uses the binary name itself).
#[must_use]
pub fn package_name(binary: &str) -> String {
    format!("harw-agent-{binary}")
}

/// Generates the crate: `Cargo.toml`, `src/main.rs` and the artifact.
///
/// # Description
/// The output depends only on `spec`: features are sorted, paths are taken
/// as given, nothing records time or environment.
#[must_use]
pub fn native_crate(spec: &NativeSpec) -> NativeCrate {
    let checks = Artifact::from_bytes(&spec.artifact)
        .ok()
        .and_then(|artifact| Bundle::from_artifact(&artifact).ok())
        .map(|bundle| IrChecks::of(&bundle))
        .unwrap_or_default();
    native_crate_with_checks(spec, checks, None)
}

/// The IR extensions the linked decoder must know, per bundle.
#[derive(Debug, Clone, Copy, Default)]
struct IrChecks {
    persona: bool,
    persona_fields: bool,
    selection: bool,
    bound: bool,
}

impl IrChecks {
    fn of(bundle: &Bundle) -> Self {
        Self {
            persona: crate::artifact_out::requires_persona_ir(bundle),
            persona_fields: crate::artifact_out::requires_persona_fields_ir(bundle),
            selection: crate::artifact_out::requires_selection_ir(bundle),
            bound: crate::artifact_out::requires_bound_runner(bundle),
        }
    }
}

pub(crate) fn release_pin(raw: &str) -> Result<ArtifactDigest, CompileError> {
    raw.parse::<ArtifactDigest>().ok()
        .filter(|digest| digest.as_bytes() != &[0; 32] && digest.to_hex() == raw)
        .ok_or_else(|| CompileError::Other(
            "native product pin must be an independent nonzero lowercase BLAKE3 digest".into(),
        ))
}

// Do not let an inherited environment replace an explicit review. Reading
// the selector once also prevents changes during generation from rebinding it.
fn select_release(
    explicit: Option<ArtifactDigest>, inherited: Option<&std::ffi::OsStr>,
) -> Result<Option<ArtifactDigest>, CompileError> {
    let legacy = inherited.map(|raw| {
        let value = raw.to_str().ok_or_else(|| CompileError::Other(
            "invalid HARW_NATIVE_WORK_RELEASE".into(),
        ))?;
        release_pin(value)
    }).transpose()?;
    if explicit.is_some_and(|pin| pin.as_bytes() == &[0; 32]
        || legacy.is_some_and(|other| other != pin))
    {
        return Err(CompileError::Other(
            "invalid or conflicting native Work release selectors".into(),
        ));
    }
    Ok(explicit.or(legacy))
}

/// Public metadata only. Validation never claims to authenticate the issuer
/// of the operator's release pin, compile the supplied Rust, or run a model.
#[derive(Serialize)]
pub(crate) struct WorkProductReport {
    pub(crate) release: ArtifactDigest,
    pub(crate) owner: ArtifactDigest,
    pub(crate) target: String,
    model_ir: crate::model_pack::ModelIr,
    model_pack: crate::model_pack::ModelPack,
    signal_graph: ArtifactDigest,
    weight_bytes: usize,
    host_bytes: usize,
    built: bool,
    activated: bool,
}

fn product_file(root: &Path, name: &str, limit: usize) -> Result<Vec<u8>, CompileError> {
    use std::io::Read;
    let path = root.join(name);
    let invalid = || CompileError::Other(format!(
        "native input {name} must be a nonempty regular file of at most {limit} bytes"
    ));
    let meta = std::fs::symlink_metadata(&path)
        .map_err(CompileError::io(format!("inspect {}", path.display())))?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > limit as u64 {
        return Err(invalid());
    }
    let file = std::fs::File::open(&path)
        .map_err(CompileError::io(format!("open {}", path.display())))?;
    let opened = file.metadata().map_err(CompileError::io(format!("inspect open {name}")))?;
    if !opened.is_file() || opened.len() != meta.len() { return Err(invalid()); }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)
        .map_err(CompileError::io(format!("read {name}")))?;
    if bytes.len() as u64 != opened.len() || bytes.len() > limit { return Err(invalid()); }
    Ok(bytes)
}

/// Offline preflight of a distinct structured review product. Read only the
/// six fixed inputs under the operator-selected directory. Never resolve a
/// factory symbol, inherit a Work release, run a build or change an install.
///
/// # Errors
/// Missing, malformed, incompatible or substituted inputs.
pub fn check_relation_product(
    root: &Path, release: &str, layout: &str, target: &str,
) -> Result<serde_json::Value, CompileError> {
    use crate::model_pack::{
        MAX_MODEL_HOST_BYTES, MAX_MODEL_IR_BYTES, MAX_MODEL_PACK_BYTES, MAX_MODEL_WEIGHTS_BYTES,
        Storage, relation_pack::{RelationBuild, assemble_relations},
    };
    let release = release_pin(release)?;
    let reviewed_layout = release_pin(layout)?;
    if !std::fs::symlink_metadata(root)
        .map_err(CompileError::io("inspect relation product"))?.is_dir()
    {
        return Err(CompileError::Other("expected a local relation product directory".into()));
    }
    let bytes = product_file(root, NATIVE_ARTIFACT_FILE, harw_agent_artifact::MAX_ARTIFACT_LEN)?;
    let artifact = Artifact::from_bytes(&bytes)
        .map_err(|_| CompileError::Other("invalid relation consumer artifact".into()))?;
    let bundle = Bundle::from_artifact(&artifact)
        .map_err(|_| CompileError::Other("invalid relation consumer bundle".into()))?;
    if bundle.header.ir.get("role").and_then(serde_json::Value::as_str) != Some("user-interface")
        || bundle.header.transport.is_some_and(|t| t.profile != TransportProfile::Offline)
    {
        return Err(CompileError::Other("relation review requires a local UIA".into()));
    }
    let ir = product_file(root, "model-ir.json", MAX_MODEL_IR_BYTES)?;
    let manifest = product_file(root, "model-pack.json", MAX_MODEL_PACK_BYTES)?;
    let declaration = product_file(root, "layout.json", MAX_MODEL_IR_BYTES)?;
    let implementation = product_file(root, "host.rs", MAX_MODEL_HOST_BYTES)?;
    let weights = product_file(root, "weights.bin", MAX_MODEL_WEIGHTS_BYTES)?;
    let checked = assemble_relations(RelationBuild {
        owner: artifact.digest(), release, reviewed_layout, target,
        implementation: &implementation, weights: &weights, storage: Storage::Embedded,
    }, &ir, &manifest, &declaration)
        .map_err(|error| CompileError::Other(error.to_string()))?;
    Ok(serde_json::json!({
        "owner": checked.owner(), "release": checked.release(),
        "layout": checked.layout().digest(), "fields": checked.layout().fields(),
        "abi": checked.pack().abi, "target": checked.pack().target,
        "interface": checked.pack().interface, "implementation": checked.pack().implementation,
        "weight_bytes": checked.weights().len(),
        "signal_graph": checked.signal_profile().checked().digest(),
        "signal_strands": checked.signal_profile().checked().order(),
        "factory_verified": false, "built": false, "activated": false,
    }))
}

/// Offline preflight of a distinct Memory/Dream FeatureRow product.
/// The artifact identity, role, release, layout and exact bytes must agree.
/// This reads no memory contents, trusts no factory symbol, and runs no build.
pub fn check_memory_context_product(
    root: &Path, role: crate::model_pack::memory_context_pack::ContextRole,
    release: &str, layout: &str, target: &str,
) -> Result<serde_json::Value, CompileError> {
    use crate::model_pack::{
        MAX_MODEL_HOST_BYTES, MAX_MODEL_IR_BYTES, MAX_MODEL_PACK_BYTES, MAX_MODEL_WEIGHTS_BYTES,
        Storage, memory_context_pack::{MemoryContextBuild, assemble_memory_context},
    };
    let release = release_pin(release)?;
    let reviewed_layout = release_pin(layout)?;
    if !std::fs::symlink_metadata(root)
        .map_err(CompileError::io("inspect memory context product"))?.is_dir()
    {
        return Err(CompileError::Other("expected a local memory context product directory".into()));
    }
    let bytes = product_file(root, NATIVE_ARTIFACT_FILE, harw_agent_artifact::MAX_ARTIFACT_LEN)?;
    let artifact = Artifact::from_bytes(&bytes)
        .map_err(|_| CompileError::Other("invalid memory context consumer artifact".into()))?;
    let bundle = Bundle::from_artifact(&artifact)
        .map_err(|_| CompileError::Other("invalid memory context consumer bundle".into()))?;
    if bundle.header.transport.is_some_and(|t| t.profile != TransportProfile::Offline) {
        return Err(CompileError::Other("memory context review requires a local consumer".into()));
    }
    let ir = product_file(root, "model-ir.json", MAX_MODEL_IR_BYTES)?;
    let manifest = product_file(root, "model-pack.json", MAX_MODEL_PACK_BYTES)?;
    let declaration = product_file(root, "layout.json", MAX_MODEL_IR_BYTES)?;
    let implementation = product_file(root, "host.rs", MAX_MODEL_HOST_BYTES)?;
    let weights = product_file(root, "weights.bin", MAX_MODEL_WEIGHTS_BYTES)?;
    let checked = assemble_memory_context(MemoryContextBuild {
        role, owner: artifact.digest(), release, layout: reviewed_layout, target,
        implementation: &implementation, weights: &weights, storage: Storage::Embedded,
    }, &ir, &manifest, &declaration)
        .map_err(|error| CompileError::Other(error.to_string()))?;
    Ok(serde_json::json!({
        "owner": checked.owner(), "role": checked.role(), "release": checked.release(),
        "layout": reviewed_layout, "interface": checked.pack().interface,
        "implementation": checked.pack().implementation, "target": checked.pack().target,
        "weight_bytes": checked.weights().len(),
        "signal_graph": checked.signal_profile().checked().digest(),
        "signal_strands": checked.signal_profile().checked().order(),
        "factory_verified": false, "built": false, "activated": false,
    }))
}

/// An explicitly selected, independently pinned product in the trusted
/// --harw-src checkout. No path or Rust identifier comes from a model pack.
struct NativeWorkProduct {
    release: ArtifactDigest,
    target: String,
    ir: Vec<u8>,
    pack: Vec<u8>,
    host: Vec<u8>,
    weights: Vec<u8>,
    signal_graph: Vec<u8>,
    report: WorkProductReport,
}

impl NativeWorkProduct {
    fn check_launch(home: Option<&str>, ir: &serde_json::Value) -> Result<(), CompileError> {
        if !home.is_some_and(|name| !name.trim().is_empty()
            && harw_home::paths::sanitize_home_name(name) == name)
        {
            return Err(CompileError::Other("native work requires a named home".into()));
        }
        if let Some(value) = ir.get("launch_contract") {
            let contract: harw_agent_dsl::ir_v2::LaunchContract = serde_json::from_value(value.clone())
                .map_err(|_| CompileError::Other("invalid native work launch contract".into()))?;
            if !contract.valid() || contract.needs_enforced_launch() {
                return Err(CompileError::Other(
                    "native work has no attested launch isolation".into(),
                ));
            }
        }
        Ok(())
    }

    fn read(
        checkout: &Path,
        release: ArtifactDigest,
        owner: ArtifactDigest,
        target: &str,
    ) -> Result<Self, CompileError> {
        use crate::model_pack::{
            MAX_MODEL_HOST_BYTES, MAX_MODEL_IR_BYTES, MAX_MODEL_PACK_BYTES,
            MAX_MODEL_WEIGHTS_BYTES, assemble_hosted_product,
        };
        let root = checkout.join("harw-native-work-product");
        if !std::fs::symlink_metadata(&root)
            .map_err(CompileError::io(format!("inspect {}", root.display())))?.is_dir()
        {
            return Err(CompileError::Other("expected a native Work product directory".into()));
        }
        // Fixed paths in the explicitly trusted source checkout only. Preserve
        // the checked bytes for code generation instead of reopening the files.
        let ir = product_file(&root, "model-ir.json", MAX_MODEL_IR_BYTES)?;
        let pack = product_file(&root, "model-pack.json", MAX_MODEL_PACK_BYTES)?;
        let host = product_file(&root, "host.rs", MAX_MODEL_HOST_BYTES)?;
        let weights = product_file(&root, "weights.bin", MAX_MODEL_WEIGHTS_BYTES)?;
        let assembled = assemble_hosted_product(release, owner, target, &ir, &pack, &host, &weights)
            .map_err(|error| CompileError::Other(error.to_string()))?;
        let signal_graph = assembled.default_signal_graph_bytes()
            .map_err(|error| CompileError::Other(error.to_string()))?;
        let graph_pin = ArtifactDigest::of(&signal_graph);
        assembled.check_default_signal_graph(graph_pin, &signal_graph)
            .map_err(|error| CompileError::Other(error.to_string()))?;
        let report = WorkProductReport {
            release: assembled.release(), owner: assembled.owner(), target: assembled.target().to_owned(),
            model_ir: *assembled.ir(), model_pack: assembled.pack().clone(),
            signal_graph: graph_pin,
            weight_bytes: weights.len(), host_bytes: host.len(), built: false, activated: false,
        };
        Ok(Self { release, target: target.to_owned(), ir, pack, host, weights, signal_graph, report })
    }

    fn build_identity(&self, home_name: &str) -> String {
        // The release binds typed manifests and provider bytes. Also isolate
        // different raw manifest encodings and named homes in Cargo's outputs.
        format!("{}/work/{}/{}/{}/{}/{}", self.report.owner, self.release, self.report.signal_graph,
            ArtifactDigest::of(self.ir.as_slice()), ArtifactDigest::of(self.pack.as_slice()),
            ArtifactDigest::of(home_name.as_bytes()))
    }

    fn entry(&self) -> String {
        format!(r#"        harw_cli::native_work_claim::CompiledWorkInput {{
            release: harw_agent_artifact::ArtifactDigest::from_bytes({:?}),
            target: {:?},
            ir: include_bytes!("../model-ir.json"),
            pack: include_bytes!("../model-pack.json"),
            weights: include_bytes!("../weights.bin"),
            source: include_bytes!("work_host.rs"),
            factory: work_host::factory,
            availability: work_host::availability,
            host: work_host::run,
        }},
        harw_agent_artifact::ArtifactDigest::from_bytes({:?}),
        include_bytes!("../signal-graph.json"),
"#, self.release.as_bytes(), self.target, self.report.signal_graph.as_bytes())
    }
}

fn native_crate_with_checks(
    spec: &NativeSpec,
    checks: IrChecks,
    work: Option<&NativeWorkProduct>,
) -> NativeCrate {
    let package = match spec.flavor {
        NativeFlavor::Runner => package_name(&spec.binary),
        NativeFlavor::Harw => spec.binary.clone(),
    };
    let (cargo_toml, main_rs) = match spec.flavor {
        NativeFlavor::Runner => (
            runner_cargo_toml(spec, &package, checks),
            runner_main_rs(spec, checks),
        ),
        NativeFlavor::Harw => (
            harw_cargo_toml(spec, &package, checks, if work.is_some() {
                NativeProductKind::Work
            } else { NativeProductKind::None }),
            harw_main_rs(spec, checks, work),
        ),
    };
    let mut generated = NativeCrate {
        package,
        files: vec![
            ("Cargo.toml".to_owned(), cargo_toml.into_bytes()),
            ("src/main.rs".to_owned(), main_rs.into_bytes()),
            (NATIVE_ARTIFACT_FILE.to_owned(), spec.artifact.clone()),
        ],
    };
    if let Some(product) = work {
        let target_check = format!(
            "fn main() {{ assert_eq!(std::env::var(\"TARGET\").as_deref(), Ok({:?})); }}\n",
            product.target,
        );
        generated.files.extend([
            ("build.rs".into(), target_check.into_bytes()),
            ("src/work_host.rs".into(), product.host.clone()),
            ("model-ir.json".into(), product.ir.clone()),
            ("model-pack.json".into(), product.pack.clone()),
            ("weights.bin".into(), product.weights.clone()),
            ("signal-graph.json".into(), product.signal_graph.clone()),
        ]);
    }
    generated
}

/// A path as a TOML basic string (quoted, escaped).
fn toml_path(path: &Path) -> String {
    toml::Value::String(path.display().to_string()).to_string()
}

fn runner_cargo_toml(spec: &NativeSpec, package: &str, checks: IrChecks) -> String {
    let dsl_dependency = dsl_dependency(spec, checks);
    let runner_path = toml_path(&spec.harw_src.join("harw-agent-runner"));
    let artifact_path = toml_path(&spec.harw_src.join("harw-agent-artifact"));
    let macros_path = toml_path(&spec.harw_src.join("harw-macros"));
    let msrv = native_transport_msrv(spec);
    let mut selected = spec.features.clone();
    if let Some(feature) = spec.transport.and_then(TransportProfile::cargo_feature) {
        selected.insert(feature.to_owned());
    }
    let features: String = selected
        .iter()
        .map(|feature| format!("    \"{feature}\",\n"))
        .collect();
    format!(
        "# Generated by `harw agent build --native` (harw {HARW_VERSION}) for\n\
         # {id} {version}. Do not edit: every build rewrites this crate.\n\
         \n\
         [package]\n\
         name = \"{package}\"\n\
         version = \"{version}\"\n\
         edition = \"2024\"\n\
         {msrv}publish = false\n\
         \n\
         [[bin]]\n\
         name = \"{binary}\"\n\
         path = \"src/main.rs\"\n\
         \n\
         [dependencies]\n\
         harw-macros = {{ path = {macros_path} }}\n\
         harw-agent-artifact = {{ path = {artifact_path} }}\n\
         {dsl_dependency}harw-agent-runner = {{ path = {runner_path}, default-features = false, features = [\n\
         {features}\
         ] }}\n\
         \n\
         [profile.release]\n\
         lto = \"thin\"\n\
         codegen-units = 16\n\
         strip = true\n\
         \n\
         # A standalone crate, not a member of the harw workspace.\n\
         [workspace]\n",
        id = spec.definition_id,
        version = spec.version,
        binary = spec.binary,
    )
}

fn runner_main_rs(spec: &NativeSpec, checks: IrChecks) -> String {
    let verification = native_verification();
    let source_check = decoder_source_check(checks);
    let registration = native_registration(spec);
    format!(
        "//! `{binary}`: the agent {id} {version}, compiled by\n\
         //! `harw agent build --native` (harw {HARW_VERSION}).\n\
         //!\n\
         //! The artifact next to this crate is embedded verbatim; the runner\n\
         //! verifies its hashes before the agent starts.\n\
         \n\
         #![forbid(unsafe_code)]\n\
         \n\
         {source_check}{registration}fn main() -> std::process::ExitCode {{\n\
         {verification}\
         \x20   harw_agent_runner::run_embedded(include_bytes!(\"../{NATIVE_ARTIFACT_FILE}\"))\n\
         }}\n",
        id = spec.definition_id,
        version = spec.version,
        binary = spec.binary,
    )
}

#[derive(Clone,Copy,PartialEq,Eq)]
enum NativeProductKind { None, Work, CommandEvidence, History(LocalHistoryKind) }

fn harw_cargo_toml(spec: &NativeSpec, package: &str, checks: IrChecks, product: NativeProductKind) -> String {
    let work=product!=NativeProductKind::None;
    let dsl_dependency = dsl_dependency(spec, checks);
    let cli_path = toml_path(&spec.harw_src.join("harw-cli"));
    let artifact_path = toml_path(&spec.harw_src.join("harw-agent-artifact"));
    let macros_path = toml_path(&spec.harw_src.join("harw-macros"));
    let msrv = native_transport_msrv(spec);
    let transport_feature = if let NativeProductKind::History(kind)=product {
        format!(", features = [\"{}\"]",kind.feature())
    } else if product==NativeProductKind::CommandEvidence {
        ", features = [\"native-work-advice\", \"native-command-evidence\"]".to_owned()
    } else if work {
        ", features = [\"native-work-advice\"]".to_owned()
    } else {
        spec.transport.and_then(TransportProfile::cargo_feature)
            .map_or_else(String::new, |feature| format!(", features = [\"{feature}\"]"))
    };
    let work_deps = if product==NativeProductKind::History(LocalHistoryKind::Job) {
        ["harw-job-runtime","harw-job-store","harw-types","harw-native-model-bridge"].into_iter()
            .map(|name| {
                let features=if name=="harw-native-model-bridge" {", features = [\"local-job-history\"]"} else {""};
                format!("{name} = {{ path = {}{features} }}\n",toml_path(&spec.harw_src.join(name)))
            }).collect::<String>()
    } else if work {
        [
            "harw-core", "harw-job-runtime", "harw-native-model", "harw-native-model-bridge",
            "harw-ops", "harw-plan", "harw-plan-bridge", "harw-runtime", "harw-session-driver",
            "harw-session-store", "harw-types",
        ].into_iter().map(|name| {
            let features = if name == "harw-native-model-bridge" {
                ", features = [\"work-state\", \"session-context\", \"os-lifecycle\"]"
            } else { "" };
            format!("{name} = {{ path = {}{features} }}\n", toml_path(&spec.harw_src.join(name)))
        }).collect::<String>()
    } else {
        String::new()
    };
    format!(
        "# Generated by `harw agent build --native` (harw {HARW_VERSION}) for the\n\
         # user-interface agent {id} {version}: a complete harw with this agent\n\
         # as its fixed root. Do not edit: every build rewrites this crate.\n\
         \n\
         [package]\n\
         name = \"{package}\"\n\
         version = \"{version}\"\n\
         edition = \"2024\"\n\
         {msrv}publish = false\n\
         \n\
         [[bin]]\n\
         name = \"{binary}\"\n\
         path = \"src/main.rs\"\n\
         \n\
         [dependencies]\n\
         harw-macros = {{ path = {macros_path} }}\n\
         harw-agent-artifact = {{ path = {artifact_path} }}\n\
         {dsl_dependency}# harw-cli with its default features: a normal harw.\n\
         {work_deps}harw-cli = {{ path = {cli_path}{transport_feature} }}\n\
         \n\
         [profile.release]\n\
         lto = \"thin\"\n\
         codegen-units = 16\n\
         \n\
         # A standalone crate, not a member of the harw workspace.\n\
         [workspace]\n",
        id = spec.definition_id,
        version = spec.version,
        binary = spec.binary,
    )
}

fn native_transport_msrv(spec: &NativeSpec) -> &'static str {
    if spec.transport.is_some_and(TransportProfile::uses_arti) {
        "rust-version = \"1.92\"\n"
    } else {
        ""
    }
}

fn harw_main_rs(spec: &NativeSpec, checks: IrChecks, work: Option<&NativeWorkProduct>) -> String {
    let (module, entry, input) = if let Some(product) = work {
        let module = "mod work_host;\n\
            const _: fn(harw_native_model::VerifiedPackage<'static>) -> Result<harw_cli::ErasedWorkEngine, harw_native_model::Error> = work_host::factory;\n\
            const _: fn(harw_native_model_bridge::registry::PackId) -> harw_cli::native_work_claim::Availability = work_host::availability;\n\
            const _: harw_cli::native_work_claim::WorkHost = work_host::run;\n";
        (module, "native_work_claim::run_compiled_work_product_with_signal_graph", product.entry())
    } else {
        ("", "run_with_embedded_uia", String::new())
    };
    let verification = native_verification();
    let source_check = decoder_source_check(checks);
    let registration = native_registration(spec);
    format!(
        "//! `{binary}`: a personalized harw (harw {HARW_VERSION}) with the\n\
         //! user-interface agent {id} {version} as its fixed root, compiled by\n\
         //! `harw agent build --native`.\n\
         //!\n\
         //! It is a complete harw with its own, independent home `~/.{home}`\n\
         //! (project-local: `.{home}`); nothing is inherited from `~/.harw`.\n\
         //! The embedded agent is the fixed root.\n\
         \n\
         #![forbid(unsafe_code)]\n\
         \n\
         {source_check}{module}{registration}fn main() -> std::process::ExitCode {{\n\
         {verification}\
         \x20   harw_cli::{entry}(\n\
         \x20       include_bytes!(\"../{NATIVE_ARTIFACT_FILE}\"),\n\
         \x20       harw_cli::HomeChoice::Named(\"{home}\"),\n\
         {input}\x20   )\n\
         }}\n",
        id = spec.definition_id,
        version = spec.version,
        binary = spec.binary,
        home = spec.home_name.as_deref().unwrap_or("harw-uia"),
    )
}

fn dsl_dependency(spec: &NativeSpec, checks: IrChecks) -> String {
    if checks.persona || checks.selection || checks.bound {
        let path = toml_path(&spec.harw_src.join("harw-agent-dsl"));
        format!("harw-agent-dsl = {{ path = {path} }}\n")
    } else {
        String::new()
    }
}

// A supplied older --harw-src can have the same version string while lacking
// the Persona decoder, its later fields or the selection fields. Bind code
// generation to the decoder's actual API: such a checkout fails to build at the
// constant. The later Persona fields imply `checks.persona`.
fn decoder_source_check(checks: IrChecks) -> String {
    let mut source = String::new();
    if checks.persona {
        source.push_str("const _: &str = harw_agent_dsl::ir_v2::PERSONA_IR_CAPABILITY;\n");
    }
    if checks.persona_fields {
        source.push_str("const _: &str = harw_agent_dsl::ir_v2::PERSONA_FIELDS_IR_CAPABILITY;\n");
    }
    if checks.selection {
        source.push_str("const _: &str = harw_agent_dsl::ir_v2::SELECTION_IR_CAPABILITY;\n");
    }
    if checks.bound {
        source.push_str("const _: &str = harw_agent_dsl::ir_v2::BOUND_AGENT_IR_CAPABILITY;\n");
    }
    if !source.is_empty() {
        source.push('\n');
    }
    source
}

fn native_registration(spec: &NativeSpec) -> String {
    let invalid = || "compile_error!(\"unbound native agent\");\n".to_owned();
    let Ok(artifact) = Artifact::from_bytes(&spec.artifact) else {
        return invalid();
    };
    let Ok(bundle) = Bundle::from_artifact(&artifact) else {
        return invalid();
    };
    let ir = &bundle.header.ir;
    let Some(role) = ir.get("role").and_then(serde_json::Value::as_str) else {
        return invalid();
    };
    if bundle.header.root != spec.definition_id
        || ir.get("id").and_then(serde_json::Value::as_str) != Some(spec.definition_id.as_str())
        || ir.get("version").and_then(serde_json::Value::as_str) != Some(spec.version.as_str())
        || (spec.flavor == NativeFlavor::Harw) != (role == "user-interface")
    {
        return invalid();
    }
    format!(
        "#[harw_macros::agent(name = {:?}, role = {role:?}, artifact = \"../{NATIVE_ARTIFACT_FILE}\", digest = {:?})]\n",
        spec.definition_id, artifact.digest().to_hex()
    )
}

fn native_verification() -> String {
    format!(
        "    if let Err(error) = harw_agent_artifact::EmbeddedArtifact::verify_current_exe_matches(\n\
         \x20       include_bytes!(\"../{NATIVE_ARTIFACT_FILE}\"),\n\
         \x20   ) {{\n\
         \x20       eprintln!(\"agent integrity check failed: {{error}}\");\n\
         \x20       return std::process::ExitCode::FAILURE;\n\
         \x20   }}\n"
    )
}

/// Finds `cargo`: every `PATH` entry, then `~/.cargo/bin`.
///
/// # Errors
/// [`CompileError::ToolchainMissing`] naming the searched locations.
pub fn find_cargo(env: &CompilerEnv) -> Result<PathBuf, CompileError> {
    let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
    let mut searched: Vec<PathBuf> = Vec::new();
    if let Some(path) = &env.path_var {
        for dir in std::env::split_paths(path) {
            searched.push(dir.join(name));
        }
    }
    if let Some(home) = &env.user_home {
        searched.push(home.join(".cargo").join("bin").join(name));
    }
    searched
        .iter()
        .find(|candidate| candidate.is_file())
        .cloned()
        .ok_or(CompileError::ToolchainMissing { searched })
}

/// Where the harw sources come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourcesOrigin {
    /// `--harw-src`.
    Flag,
    /// `HARW_SRC`.
    Env,
    /// The install record.
    InstallRecord,
}

/// Finds the harw sources: `--harw-src`, `HARW_SRC`, the install record.
///
/// # Errors
/// [`CompileError::SourcesMissing`] if none is set or the directory does
/// not contain the runner crate.
pub fn find_sources(
    env: &CompilerEnv,
    flag: Option<&Path>,
    flavor: NativeFlavor,
) -> Result<(PathBuf, SourcesOrigin), CompileError> {
    let candidate = flag
        .map(|path| (env.resolve(path), SourcesOrigin::Flag))
        .or_else(|| {
            env.env_harw_src
                .clone()
                .map(|path| (path, SourcesOrigin::Env))
        })
        .or_else(|| {
            env.install_record()
                .and_then(|record| record.source_dir)
                .map(|path| (path, SourcesOrigin::InstallRecord))
        });
    let Some((dir, origin)) = candidate else {
        return Err(CompileError::SourcesMissing {
            candidate: None,
            reason: "no source directory is known".to_owned(),
        });
    };
    if !dir.join("Cargo.toml").is_file() {
        return Err(CompileError::SourcesMissing {
            candidate: Some(dir),
            reason: "it has no Cargo.toml".to_owned(),
        });
    }
    let (needed, why) = match flavor {
        NativeFlavor::Runner => (
            "harw-agent-runner",
            "it has no harw-agent-runner crate (the runner arrives with #22 wave 3; update the checkout)",
        ),
        NativeFlavor::Harw => ("harw-cli", "it has no harw-cli crate"),
    };
    if !dir.join(needed).join("Cargo.toml").is_file() {
        return Err(CompileError::SourcesMissing {
            candidate: Some(dir),
            reason: why.to_owned(),
        });
    }
    Ok((dir, origin))
}

/// The cache key of a native build: artifact, features, target, harw
/// version and source directory.
#[must_use]
pub fn cache_key(
    artifact_digest: &str,
    features: &BTreeSet<String>,
    target: &str,
    src: &Path,
) -> String {
    let mut material = format!(
        "{artifact_digest}\n{target}\n{HARW_VERSION}\n{}\n",
        src.display()
    );
    for feature in features {
        material.push_str(feature);
        material.push('\n');
    }
    harw_agent_artifact::ArtifactDigest::of(material.as_bytes())
        .to_hex()
        .chars()
        .take(32)
        .collect()
}

/// Writes `bytes` to `path` unless the file already has exactly these bytes
/// (keeps mtimes stable, so cargo's fingerprints stay valid).
fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<(), CompileError> {
    if std::fs::read(path).is_ok_and(|existing| existing == bytes) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(CompileError::io(format!("create {}", parent.display())))?;
    }
    std::fs::write(path, bytes).map_err(CompileError::io(format!("write {}", path.display())))
}

/// A finished native build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NativeOutput {
    /// What the crate links.
    pub flavor: NativeFlavor,
    /// The generated crate directory.
    pub crate_dir: PathBuf,
    /// Pinned Work release when this was an explicitly selected product.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_release: Option<ArtifactDigest>,
    /// The binary cargo produced (Work products have isolated target directories).
    pub binary: PathBuf,
    /// The harw sources used.
    pub harw_src: PathBuf,
    /// Where they came from.
    pub sources_origin: SourcesOrigin,
    /// The cargo executable used.
    pub cargo: PathBuf,
}

/// Runs the native backend.
#[derive(Debug, Clone)]
pub struct NativeBackend<'a> {
    /// The environment.
    pub env: &'a CompilerEnv,
    /// `--harw-src`.
    pub harw_src: Option<&'a Path>,
    /// Target triple (`--target`, else the host).
    pub target: &'a str,
    /// Optional explicit selection. An inherited pin may only agree.
    pub work_release: Option<ArtifactDigest>,
}

impl NativeBackend<'_> {
    /// Checks the prerequisites (sources, cargo) without building.
    ///
    /// # Errors
    /// As [`find_sources`] and [`find_cargo`].
    pub fn prerequisites(
        &self,
        flavor: NativeFlavor,
    ) -> Result<(PathBuf, SourcesOrigin, PathBuf), CompileError> {
        let (src, origin) = find_sources(self.env, self.harw_src, flavor)?;
        let cargo = find_cargo(self.env)?;
        Ok((src, origin, cargo))
    }

    fn selected_product(
        &self, flavor: NativeFlavor, home_name: Option<&str>, artifact: &Artifact,
        bundle: &Bundle, harw_src: &Path,
    ) -> Result<Option<NativeWorkProduct>, CompileError> {
        let inherited = std::env::var_os("HARW_NATIVE_WORK_RELEASE");
        let Some(release) = select_release(self.work_release, inherited.as_deref())? else {
            return Ok(None);
        };
        if flavor != NativeFlavor::Harw || self.harw_src.is_none_or(|p| p.as_os_str().is_empty())
            || bundle.header.ir.get("role").and_then(serde_json::Value::as_str) != Some("user-interface")
            || bundle.header.transport.is_some_and(|t| t.profile != TransportProfile::Offline)
        {
            return Err(CompileError::Other(
                "native Work requires an explicit --harw-src and a local UIA".into(),
            ));
        }
        NativeWorkProduct::check_launch(home_name, &bundle.header.ir)?;
        NativeWorkProduct::read(harw_src, release, artifact.digest(), self.target).map(Some)
    }

    pub(super) fn check_product(
        &self, home_name: Option<&str>, artifact: &Artifact, bundle: &Bundle,
    ) -> Result<WorkProductReport, CompileError> {
        let (src, _) = find_sources(self.env, self.harw_src, NativeFlavor::Harw)?;
        self.selected_product(NativeFlavor::Harw, home_name, artifact, bundle, &src)?
            .map(|work| work.report)
            .ok_or_else(|| CompileError::Other("missing native Work selection".into()))
    }

    /// Generates the crate into the cache and runs `cargo build --release`.
    ///
    /// # Description
    /// The crate goes to `~/.harw/cache/agent-builds/<key>/` together with
    /// the source checkout's `rust-toolchain.toml` (so rustup picks the
    /// pinned toolchain) and `Cargo.lock` (same dependency versions as harw).
    /// Ordinary builds share `~/.harw/cache/agent-builds/target`. A selected
    /// Work product has a separate target directory per build key. Cargo's
    /// output goes to stderr.
    ///
    /// # Errors
    /// Prerequisite errors, [`CompileError::Io`], or
    /// [`CompileError::CargoFailed`].
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        &self,
        flavor: NativeFlavor,
        home_name: Option<&str>,
        binary: &str,
        definition_id: &str,
        version: &str,
        artifact: &harw_agent_artifact::Artifact,
        features: &BTreeSet<String>,
        progress: &mut dyn FnMut(&str),
    ) -> Result<NativeOutput, CompileError> {
        let (harw_src, sources_origin) = find_sources(self.env, self.harw_src, flavor)?;
        let digest = artifact.digest().to_hex();
        let bundle = Bundle::from_artifact(artifact).map_err(CompileError::Bundle)?;
        let work = self.selected_product(flavor, home_name, artifact, &bundle, &harw_src)?;
        let cargo = find_cargo(self.env)?;
        let identity = match &work {
            Some(product) => product.build_identity(home_name.ok_or_else(||
                CompileError::Other("native Work requires a named home".into()))?),
            None => digest.clone(),
        };
        let key = cache_key(&identity, features, self.target, &harw_src);
        let cache = self.env.build_cache_dir();
        let crate_dir = cache.join(&key);
        let checks = IrChecks::of(&bundle);
        let generated = native_crate_with_checks(
            &NativeSpec {
                flavor,
                home_name: home_name.map(str::to_owned),
                binary: binary.to_owned(),
                definition_id: definition_id.to_owned(),
                version: version.to_owned(),
                harw_src: harw_src.clone(),
                features: features.clone(),
                transport: bundle.header.transport.map(|manifest| manifest.profile),
                artifact: artifact.to_bytes(),
            },
            checks,
            work.as_ref(),
        );
        progress(&format!(
            "generating {} in {}",
            generated.package,
            crate_dir.display()
        ));
        for (path, bytes) in &generated.files {
            write_if_changed(&crate_dir.join(path), bytes)?;
        }
        for shared in ["rust-toolchain.toml", "Cargo.lock"] {
            if let Ok(bytes) = std::fs::read(harw_src.join(shared)) {
                write_if_changed(&crate_dir.join(shared), &bytes)?;
            }
        }
        let blobs = crate::cache::store_blobs(&cache, artifact)?;
        crate::cache::CacheStamp {
            harw_version: HARW_VERSION.to_owned(),
            name: binary.to_owned(),
            artifact_digest: digest,
            target: self.target.to_owned(),
            last_used: crate::cache::unix_now(),
            blobs,
        }
        .write(&crate_dir)?;

        let shared = cache.join(crate::cache::TARGET_DIR);
        let target_dir = if work.is_some() {
            shared.join("native-work").join(&key)
        } else {
            shared
        };
        let mut command = Command::new(&cargo);
        command
            .arg("build")
            .arg("--release")
            .arg("--manifest-path")
            .arg(crate_dir.join("Cargo.toml"))
            .current_dir(&crate_dir)
            .env("CARGO_TARGET_DIR", &target_dir)
            .stdin(Stdio::null())
            .stdout(stderr_stdio())
            .stderr(Stdio::inherit());
        if self.target != self.env.host_target {
            command.arg("--target").arg(self.target);
        }
        progress(&format!(
            "running {} build --release (the first build compiles harw and can take minutes)",
            cargo.display()
        ));
        let status = command
            .status()
            .map_err(CompileError::io(format!("start {}", cargo.display())))?;
        if !status.success() {
            return Err(CompileError::CargoFailed {
                status: status.to_string(),
                crate_dir,
            });
        }
        let mut release = target_dir;
        if self.target != self.env.host_target {
            release.push(self.target);
        }
        release.push("release");
        let file_name = if self.target.contains("windows") {
            format!("{binary}.exe")
        } else {
            binary.to_owned()
        };
        Ok(NativeOutput {
            flavor,
            crate_dir,
            binary: release.join(file_name),
            work_release: work.as_ref().map(|product| product.release),
            harw_src,
            sources_origin,
            cargo,
        })
    }
}

/// Cargo's stdout goes to our stderr, so `--json` output stays clean.
fn stderr_stdio() -> Stdio {
    Stdio::from(std::io::stderr())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> NativeSpec {
        NativeSpec {
            flavor: NativeFlavor::Runner,
            home_name: None,
            binary: "evidence-critic".to_owned(),
            definition_id: "harwness.agent.evidence-critic@1".to_owned(),
            version: "1.0.0".to_owned(),
            harw_src: PathBuf::from("/opt/harw-src"),
            features: ["cli", "core", "knowledge", "mcp", "tool-doc", "tool-fs"]
                .iter()
                .map(|feature| (*feature).to_owned())
                .collect(),
            transport: None,
            artifact: b"HARWAGNT-test".to_vec(),
        }
    }

    fn golden(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("golden")
            .join("native")
            .join(name);
        std::fs::read_to_string(path).unwrap_or_default()
    }

    /// Set `HARW_UPDATE_GOLDEN=1` to rewrite the golden files.
    fn check_golden(name: &str, actual: &str) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("golden")
            .join("native")
            .join(name);
        if std::env::var_os("HARW_UPDATE_GOLDEN").is_some() {
            let written = std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))
                .and_then(|()| std::fs::write(&path, actual));
            assert!(written.is_ok(), "write {}", path.display());
            return;
        }
        assert_eq!(actual, golden(name), "golden file {name} differs");
    }

    #[test]
    fn both_native_flavors_link_only_the_selected_transport_feature() {
        for flavor in [NativeFlavor::Runner, NativeFlavor::Harw] {
            let mut input = spec();
            input.flavor = flavor;
            input.transport = Some(TransportProfile::AgentOutbound);
            let cargo = native_crate(&input).text("Cargo.toml").unwrap_or_default();
            assert!(cargo.contains("\"eop-agent-outbound\""), "{cargo}");
            assert!(!cargo.contains("eop-dual-plane"), "{cargo}");
            assert!(cargo.contains("rust-version = \"1.92\""), "{cargo}");
            input.transport = Some(TransportProfile::Offline);
            let cargo = native_crate(&input).text("Cargo.toml").unwrap_or_default();
            assert!(!cargo.contains("eop-"), "{cargo}");
        }
    }

    fn bind_fixture(spec: &mut NativeSpec, role: &str) -> Result<String, Box<dyn std::error::Error>> {
        let artifact = harw_agent_artifact::BundleBuilder::new(harw_agent_artifact::AgentInput {
            id: spec.definition_id.clone(),
            name: spec.binary.clone(),
            ir: serde_json::json!({"id": spec.definition_id, "version": spec.version, "role": role}),
            files: Vec::new(),
            children: Vec::new(),
        }).build()?;
        spec.artifact = artifact.to_bytes();
        Ok(artifact.digest().to_hex())
    }

    #[test]
    fn native_work_requires_named_home_and_refuses_unattested_launch() {
        let ir = serde_json::json!({});
        assert!(NativeWorkProduct::check_launch(Some("work"), &ir).is_ok());
        for home in [None, Some(""), Some("  "), Some("../work")] {
            assert!(NativeWorkProduct::check_launch(home, &ir).is_err());
        }
        let limited = harw_agent_dsl::ir_v2::LaunchContract {
            sandbox: Default::default(),
            memory_max_bytes: Some(4096),
            pids_max: None,
        };
        for ir in [
            serde_json::json!({"launch_contract": limited}),
            serde_json::json!({"launch_contract": null}),
        ] {
            assert!(NativeWorkProduct::check_launch(Some("work"), &ir).is_err());
        }
    }

    #[test]
    fn release_selection_never_substitutes_an_ambient_pin() -> Result<(), CompileError> {
        use std::ffi::OsStr;
        let release = ArtifactDigest::of(b"review");
        let text = release.to_hex();
        let same = Some(OsStr::new(&text));
        assert_eq!(select_release(None, None)?, None);
        assert_eq!(select_release(None, same)?, Some(release));
        assert_eq!(select_release(Some(release), same)?, Some(release));
        let other = ArtifactDigest::of(b"other");
        assert!(select_release(Some(other), same).is_err());
        assert!(select_release(Some(release), Some(OsStr::new(""))).is_err());
        assert!(release_pin(&"0".repeat(64)).is_err());
        assert!(release_pin(&"A".repeat(64)).is_err());
        Ok(())
    }

    #[test]
    fn product_inputs_are_bounded_regular_files() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let input = root.join("host.rs");
        std::fs::write(&input, b"")?;
        assert!(product_file(root, "host.rs", 5).is_err());
        std::fs::write(&input, b"12345")?;
        assert_eq!(product_file(root, "host.rs", 5)?, b"12345");
        assert!(product_file(root, "host.rs", 4).is_err());
        std::fs::create_dir(root.join("folder"))?;
        assert!(product_file(root, "folder", 5).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&input, root.join("alias"))?;
            assert!(product_file(root, "alias", 5).is_err());
        }
        Ok(())
    }

    #[test]
    fn generated_product_pins_host_and_requires_all_symbols() -> Result<(), Box<dyn std::error::Error>> {
        use crate::model_pack::{
            Capability, Component, ModelAbi, ModelIr, ModelPack, ModelSchema, PackSchema,
            Requirement, Storage, WORK_INTERFACE_V1, Weights, WorkGuard,
        };
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("harw-native-work-product");
        std::fs::create_dir(&root)?;
        let mut spec = spec();
        spec.flavor = NativeFlavor::Harw;
        spec.home_name = Some("work".to_owned());
        spec.harw_src = dir.path().to_owned();
        let owner = bind_fixture(&mut spec, "user-interface")?.parse::<ArtifactDigest>()?;
        let source = b"// only source pinning is tested here";
        let weights = b"fixture";
        let target = "x86_64-unknown-linux-gnu";
        let pack = ModelPack {
            schema: PackSchema::V1,
            product: harw_agent_dsl::ids::DefinitionId::parse("fixture.model.review@1")?,
            version: serde_json::from_str(r#""1.0.0""#)?,
            target: target.into(),
            components: vec![Component {
                capability: Capability::WorkAdvice,
                abi: ModelAbi::WorkStateV1,
                interface: ArtifactDigest::of(WORK_INTERFACE_V1),
                implementation: ArtifactDigest::of(source),
            }],
            weights: Some(Weights { storage: Storage::Embedded, digest: ArtifactDigest::of(weights) }),
        };
        let ir = ModelIr {
            schema: ModelSchema::V1,
            owner,
            pack: pack.digest()?,
            work_advice: Requirement::Required,
            work_guard: WorkGuard::HostedTurnV1,
            memory_review: Requirement::Optional,
            context_review: Requirement::Forbidden,
            weights: Requirement::Required,
        };
        let release = ir.digest()?;
        std::fs::write(root.join("model-ir.json"), serde_json::to_vec(&ir)?)?;
        std::fs::write(root.join("model-pack.json"), serde_json::to_vec(&pack)?)?;
        std::fs::write(root.join("weights.bin"), weights)?;
        let read = || NativeWorkProduct::read(dir.path(), release, owner, target);
        assert!(read().is_err());
        std::fs::write(root.join("host.rs"), source)?;
        let product = read()?;
        assert_eq!(product.report.owner, owner);
        assert_eq!(product.report.release, release);
        assert_eq!(product.report.model_pack, pack);
        assert!(product.build_identity("one").contains(&product.report.signal_graph.to_hex()));
        let graph: crate::model_pack::signal_graph::SignalGraph = serde_json::from_slice(&product.signal_graph)?;
        use crate::model_pack::signal_graph::{Activation, BudgetPolicy, HostBudget, HostBudgetKind, StrandKind};
        assert_eq!(graph.strands.len(), 1);
        assert_eq!(graph.strands[0].kind, StrandKind::WorkState);
        assert_eq!(graph.strands[0].activation, Activation::OnDemand);
        assert_eq!(graph.strands[0].budget, BudgetPolicy::Inherited(HostBudget { inherit: HostBudgetKind::HostedWorkV1 }));
        assert_ne!(graph.strands[0].input_schema, graph.strands[0].output_schema);
        let ir_bytes = serde_json::to_vec(&ir)?;
        let pack_bytes = serde_json::to_vec(&pack)?;
        let assembled = crate::model_pack::assemble_hosted_product(release, owner, target,
            &ir_bytes, &pack_bytes, source, weights)?;
        assert!(assembled.check_default_signal_graph(product.report.signal_graph, &product.signal_graph).is_ok());
        let actual: [crate::model_pack::CompiledComponent<(), ()>; 1] = [
            crate::model_pack::CompiledComponent {
                abi: ModelAbi::WorkStateV1, interface: WORK_INTERFACE_V1,
                implementation: ArtifactDigest::of(source), factory: |_| panic!("no factory call"),
            },
        ];
        let linked = ir.compile(release, &pack, target, &actual, Some((Storage::Embedded, weights)))?;
        assert_eq!(linked.signal_profile().bytes(), product.signal_graph.as_slice());
        assert_eq!(linked.signal_profile().checked().digest(), product.report.signal_graph);
        assert!(assembled.check_default_signal_graph(owner, &product.signal_graph).is_err());
        assert!(assembled.check_default_signal_graph(product.report.signal_graph, b"{}").is_err());
        let mut wrong = graph;
        wrong.strands[0].activation = Activation::OnSignal;
        assert!(assembled.check_default_signal_graph(wrong.digest()?,
            &harw_agent_artifact::canonical_json(&serde_json::to_value(&wrong)?)).is_err());
        assert!(!product.report.built && !product.report.activated);
        assert_ne!(product.build_identity("one"), product.build_identity("two"));
        // No tools are present in this isolated compiler environment.
        // Match the exact fixture pin when an explicit operator selected one.
        let env = CompilerEnv::isolated(dir.path().join("home"), dir.path().to_path_buf());
        std::fs::write(dir.path().join("Cargo.toml"), "")?;
        std::fs::create_dir(dir.path().join("harw-cli"))?;
        std::fs::write(dir.path().join("harw-cli/Cargo.toml"), "")?;
        let native = NativeBackend {
            env: &env, harw_src: Some(dir.path()), target, work_release: Some(release),
        };
        let artifact = Artifact::from_bytes(&spec.artifact)?;
        let bundle = Bundle::from_artifact(&artifact)?;
        let result = native.check_product(Some("work"), &artifact, &bundle);
        if select_release(Some(release), std::env::var_os("HARW_NATIVE_WORK_RELEASE").as_deref()).is_ok() {
            let report = result?;
            assert_eq!(report.model_ir, ir);
            assert!(!report.built && !report.activated);
        } else {
            assert!(result.is_err());
        }
        assert!(native.check_product(None, &artifact, &bundle).is_err());
        assert!(!env.bin_dir().exists() && !env.build_cache_dir().exists());
        for unsupported in [
            ModelIr { work_guard: WorkGuard::LiveClaimV1, ..ir },
            ModelIr { work_advice: Requirement::Forbidden, ..ir },
            ModelIr { weights: Requirement::Forbidden, ..ir },
            ModelIr { memory_review: Requirement::Required, ..ir },
            ModelIr { context_review: Requirement::Required, ..ir },
        ] {
            assert!(unsupported.check_hosted_product(
                unsupported.digest()?, owner, &pack, target, source, weights,
            ).is_err());
        }
        let mut legacy = pack.clone();
        legacy.components[0].interface =
            ArtifactDigest::of(b"harwness.work-state/v1:NativeWorkState->NativeWorkAdvice");
        let obsolete = ModelIr { pack: legacy.digest()?, ..ir };
        assert_eq!(
            obsolete.check_hosted_product(
                obsolete.digest()?, owner, &legacy, target, source, weights,
            ),
            Err(crate::model_pack::LinkError::Interface),
        );
        let generated = native_crate_with_checks(&spec, IrChecks::default(), Some(&product));
        let main = generated.text("src/main.rs").unwrap_or_default();
        for required in ["mod work_host;", "native_work_claim::run_compiled_work_product_with_signal_graph(",
            "include_bytes!(\"../signal-graph.json\")",
            "const _: fn(harw_native_model::VerifiedPackage<'static>)",
            "harw_cli::native_work_claim::Availability = work_host::availability;",
            "const _: harw_cli::native_work_claim::WorkHost = work_host::run;",
            "factory: work_host::factory", "availability: work_host::availability",
            "host: work_host::run", "source: include_bytes!(\"work_host.rs\")"]
        {
            assert!(main.contains(required), "{main}");
        }
        assert!(!main.contains("run_with_embedded_uia("));
        assert!(generated.text("build.rs").unwrap_or_default().contains(target));
        assert_eq!(generated.text("signal-graph.json").as_deref().map(str::as_bytes), Some(product.signal_graph.as_slice()));
        assert!(generated.text("Cargo.toml").unwrap_or_default().contains("native-work-advice"));
        assert!(generated.text("Cargo.toml").unwrap_or_default().contains("os-lifecycle"));
        assert!(NativeWorkProduct::read(dir.path(), owner, owner, target).is_err());
        assert!(NativeWorkProduct::read(dir.path(), release, release, target).is_err());
        assert!(NativeWorkProduct::read(dir.path(), release, owner, "other").is_err());
        std::fs::write(root.join("host.rs"), b"substituted")?;
        let saved = native_crate_with_checks(&spec, IrChecks::default(), Some(&product));
        assert_eq!(saved, generated);
        assert!(read().is_err());
        std::fs::write(root.join("host.rs"), source)?;
        std::fs::write(root.join("weights.bin"), b"substituted")?;
        assert!(read().is_err());
        Ok(())
    }

    #[test]
    fn rejects_native_identity_version_and_role_mismatch() -> Result<(), Box<dyn std::error::Error>> {
        let mut input = spec();
        assert!(native_registration(&input).starts_with("compile_error!"));
        let digest = bind_fixture(&mut input, "worker")?;
        assert!(native_registration(&input).contains(&digest));
        input.flavor = NativeFlavor::Harw;
        assert!(native_registration(&input).starts_with("compile_error!"));
        input.flavor = NativeFlavor::Runner;
        input.version = "1.0.1".into();
        assert!(native_registration(&input).starts_with("compile_error!"));
        input.version = "1.0.0".into();
        input.definition_id = "other.agent.demo@1".into();
        assert!(native_registration(&input).starts_with("compile_error!"));
        Ok(())
    }

    #[test]
    fn test_native_codegen_matches_the_golden_files() -> Result<(), Box<dyn std::error::Error>> {
        let mut input = spec();
        let digest = bind_fixture(&mut input, "worker")?;
        let generated = native_crate(&input);
        assert_eq!(generated.package, "harw-agent-evidence-critic");
        let paths: Vec<&str> = generated
            .files
            .iter()
            .map(|(path, _)| path.as_str())
            .collect();
        assert_eq!(paths, ["Cargo.toml", "src/main.rs", "agent.harwa"]);
        let cargo_toml = generated.text("Cargo.toml").unwrap_or_default();
        let main_rs = generated.text("src/main.rs").unwrap_or_default();
        check_golden(
            "Cargo.toml.golden",
            &cargo_toml.replace(HARW_VERSION, "<harw-version>"),
        );
        check_golden(
            "main.rs.golden",
            &main_rs.replace(&digest, "<artifact-digest>").replace(HARW_VERSION, "<harw-version>"),
        );
        assert!(
            toml::from_str::<toml::Table>(&cargo_toml).is_ok(),
            "the generated Cargo.toml parses"
        );
        Ok(())
    }

    #[test]
    fn test_native_codegen_for_the_uia_is_a_complete_harw() -> Result<(), Box<dyn std::error::Error>> {
        let mut uia = spec();
        uia.flavor = NativeFlavor::Harw;
        uia.binary = "harw-mia".to_owned();
        uia.definition_id = "user.agent.mia@1".to_owned();
        uia.home_name = Some("mia".to_owned());
        let digest = bind_fixture(&mut uia, "user-interface")?;
        let generated = native_crate(&uia);
        let cargo_toml = generated.text("Cargo.toml").unwrap_or_default();
        let main_rs = generated.text("src/main.rs").unwrap_or_default();
        check_golden(
            "Cargo.uia.toml.golden",
            &cargo_toml.replace(HARW_VERSION, "<harw-version>"),
        );
        check_golden(
            "main.uia.rs.golden",
            &main_rs.replace(&digest, "<artifact-digest>").replace(HARW_VERSION, "<harw-version>"),
        );
        assert!(main_rs.contains("harw_cli::run_with_embedded_uia"));
        assert!(!cargo_toml.contains("harw-agent-runner"));
        assert!(toml::from_str::<toml::Table>(&cargo_toml).is_ok());
        Ok(())
    }

    /// `Cargo.toml` and `src/main.rs` for a bundle whose root has this IR.
    fn generated(
        flavor: NativeFlavor,
        ir: serde_json::Value,
    ) -> Result<(String, String), Box<dyn std::error::Error>> {
        let mut input = spec();
        input.flavor = flavor;
        input.artifact = harw_agent_artifact::BundleBuilder::new(harw_agent_artifact::AgentInput {
            id: "test.agent.demo@1".to_owned(),
            name: "demo".to_owned(),
            ir,
            files: Vec::new(),
            children: Vec::new(),
        })
        .build()?
        .to_bytes();
        let generated = native_crate(&input);
        let cargo_toml = generated.text("Cargo.toml").ok_or("Cargo.toml")?;
        let main_rs = generated.text("src/main.rs").ok_or("src/main.rs")?;
        Ok((cargo_toml, main_rs))
    }

    #[test]
    fn test_native_codegen_binds_the_decoder_to_the_fields_in_use()
    -> Result<(), Box<dyn std::error::Error>> {
        const PERSONA: &str = "const _: &str = harw_agent_dsl::ir_v2::PERSONA_IR_CAPABILITY;\n";
        const FIELDS: &str =
            "const _: &str = harw_agent_dsl::ir_v2::PERSONA_FIELDS_IR_CAPABILITY;\n";
        const SELECTION: &str = "const _: &str = harw_agent_dsl::ir_v2::SELECTION_IR_CAPABILITY;\n";
        let launch = serde_json::json!({"launch_contract": {"network": "required"}});
        let persona = serde_json::json!({"persona": {"identity": {}}});
        let selection = serde_json::json!({"spawn": {"pass_on_tools": ["shell.exec"]}});
        let both = serde_json::json!({"persona": {"identity": {}}, "selection": {}});
        let languages = serde_json::json!({"persona": {"by_language": {"de": {}}}});
        let all = serde_json::json!({"persona": {"by_language": {"de": {}}}, "selection": {}});
        for flavor in [NativeFlavor::Runner, NativeFlavor::Harw] {
            for (ir, checks) in [
                (&launch, "const _: &str = harw_agent_dsl::ir_v2::BOUND_AGENT_IR_CAPABILITY;\n".to_owned()),
                (&persona, PERSONA.to_owned()),
                (&selection, SELECTION.to_owned()),
                (&both, format!("{PERSONA}{SELECTION}")),
                (&languages, format!("{PERSONA}{FIELDS}")),
                (&all, format!("{PERSONA}{FIELDS}{SELECTION}")),
            ] {
                let (cargo_toml, main_rs) = generated(flavor, ir.clone())?;
                let manifest: toml::Table = toml::from_str(&cargo_toml)?;
                assert!(
                    manifest["dependencies"].get("harw-agent-dsl").is_some(),
                    "{cargo_toml}"
                );
                assert_eq!(cargo_toml.matches("harw-agent-dsl = ").count(), 1);
                assert!(
                    main_rs.contains(&format!("#![forbid(unsafe_code)]\n\n{checks}\n")) && main_rs.contains("compile_error!"),
                    "{main_rs}"
                );
            }
            let (cargo_toml, main_rs) = generated(flavor, serde_json::json!({"name": "demo"}))?;
            assert!(!cargo_toml.contains("harw-agent-dsl"), "{cargo_toml}");
            assert!(!main_rs.contains("IR_CAPABILITY"), "{main_rs}");
        }
        Ok(())
    }

    #[test]
    fn test_native_codegen_is_deterministic_and_feature_order_independent() {
        let first = native_crate(&spec());
        let mut reordered = spec();
        reordered.features = reordered.features.into_iter().rev().collect();
        assert_eq!(first, native_crate(&reordered));
    }

    #[test]
    fn test_missing_sources_and_toolchain_are_clear_errors() -> Result<(), String> {
        let env = CompilerEnv::isolated(PathBuf::from("/nonexistent/home"), PathBuf::from("/"));
        let error = find_sources(&env, None, NativeFlavor::Runner)
            .err()
            .ok_or("no sources are known, yet sources were found")?;
        assert!(error.to_string().contains("--harw-src"));
        let error = find_sources(
            &env,
            Some(Path::new("/nonexistent/src")),
            NativeFlavor::Harw,
        )
        .err()
        .ok_or("the flag names a missing directory")?;
        assert!(matches!(
            error,
            CompileError::SourcesMissing {
                candidate: Some(_),
                ..
            }
        ));
        let error = find_cargo(&env)
            .err()
            .ok_or("no PATH and no HOME, yet cargo was found")?;
        assert!(error.to_string().contains("rustup.rs"));
        Ok(())
    }

    #[test]
    fn test_cache_key_changes_with_every_input() {
        let features: BTreeSet<String> = ["core".to_owned()].into();
        let src = Path::new("/src");
        let base = cache_key("aa", &features, "x86_64-unknown-linux-gnu", src);
        assert_eq!(base.len(), 32);
        assert_ne!(
            base,
            cache_key("ab", &features, "x86_64-unknown-linux-gnu", src)
        );
        assert_ne!(
            base,
            cache_key("aa", &BTreeSet::new(), "x86_64-unknown-linux-gnu", src)
        );
        assert_ne!(
            base,
            cache_key("aa", &features, "aarch64-unknown-linux-gnu", src)
        );
        assert_ne!(
            base,
            cache_key(
                "aa",
                &features,
                "x86_64-unknown-linux-gnu",
                Path::new("/other")
            )
        );
    }
}
