//! The backends and the build orchestration.
//!
//! - **Backend A (default)**: the artifact is appended to a copy of the
//!   prebuilt `harw-agent-runner` ([`runner`] finds it and checks its
//!   capabilities). With `--artifact-only` only the `.harwa` file is made.
//! - **Backend B (`--native`)**: [`native`] generates a crate and runs cargo.
//! - **Install files**: a Linux build with a transport profile also gets the
//!   unit, account and Containerfile of [`package`] next to the executable.
//!
//! Every build is installed as a version under `~/.harw/bin`
//! ([`crate::bin_dir`]); `-o` additionally copies the result. After a
//! native build the cache collector runs ([`crate::cache`]).

pub mod native;
pub mod package;
pub mod runner;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use harw_agent_artifact::{EmbeddedArtifact, append_to_executable, write_executable};
use serde::Serialize;

use crate::bin_dir::{BUILD_RECORD_SCHEMA, BinDir, BuildRecord, InstalledVersion, RemovedVersion};
use crate::cache::{
    AgentCompilerSettings, GcPolicy, GcReport, collect_garbage, stale_runner_dirs, unix_now,
};
use crate::compiler::Compiled;
use crate::env::{CompilerEnv, HARW_VERSION};
use crate::error::CompileError;
use native::{NativeBackend, NativeFlavor, NativeOutput};
use runner::{RunnerCandidate, RunnerProbe, locate_runner};

/// What `harw agent build` was asked to do (interfaces are a compiler
/// option: they change the IR before the passes).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildOptions {
    /// Backend B.
    pub native: bool,
    /// Only the `.harwa` artifact, no runner.
    pub artifact_only: bool,
    /// `--runner`.
    pub runner: Option<PathBuf>,
    /// `-o`.
    pub output: Option<PathBuf>,
    /// `--target`.
    pub target: Option<String>,
    /// `--harw-src`.
    pub harw_src: Option<PathBuf>,
    /// Optional independently reviewed ModelIR pin for an explicit native UIA.
    pub work_release: Option<harw_agent_artifact::ArtifactDigest>,
    /// Native UIA builds: the personalized harw's own home name
    /// (`~/.<name>`).
    pub home_name: Option<String>,
}

/// The backend a build used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackendKind {
    /// Artifact appended to the prebuilt runner.
    Artifact,
    /// Only the artifact file.
    ArtifactOnly,
    /// Generated crate plus cargo.
    Native,
}

impl BackendKind {
    /// Label (`artifact`, `artifact-only`, `native`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Artifact => "artifact",
            Self::ArtifactOnly => "artifact-only",
            Self::Native => "native",
        }
    }
}

/// The result of a build.
#[derive(Debug, Clone, Serialize)]
pub struct BuildReport {
    /// Binary name.
    pub name: String,
    /// Definition ID.
    pub definition_id: String,
    /// Definition version.
    pub version: String,
    /// Backend.
    pub backend: BackendKind,
    /// Target triple.
    pub target: String,
    /// Artifact digest (hex).
    pub artifact_digest: String,
    /// v7 snapshot (hex).
    pub snapshot: String,
    /// Interfaces.
    pub interfaces: Vec<String>,
    /// Runner features the agent needs.
    pub features: Vec<String>,
    /// The installed version.
    pub installed: InstalledVersion,
    /// Install files written next to the executable.
    pub package: Vec<PathBuf>,
    /// The `-o` copy.
    pub output: Option<PathBuf>,
    /// The runner used (backend A).
    pub runner: Option<RunnerCandidate>,
    /// The native build (backend B).
    pub native: Option<NativeOutput>,
    /// Cache collection after a native build.
    pub gc: Option<GcReport>,
    /// Versions removed by `[agent_compiler] keep_versions`.
    pub pruned_versions: Vec<RemovedVersion>,
    /// Notes (runner version mismatch, …).
    pub notes: Vec<String>,
}

/// The runner features an agent needs: its providers, `core` and its
/// interfaces, sorted.
#[must_use]
pub fn required_features(compiled: &Compiled) -> BTreeSet<String> {
    let mut features = compiled.unit.features.clone();
    for interface in &compiled.unit.ir.binary.interfaces {
        features.insert(interface.as_str().to_owned());
    }
    features
}

fn build_inputs(
    env: &CompilerEnv, compiled: &Compiled, options: &BuildOptions,
) -> Result<(harw_agent_artifact::Bundle, String), CompileError> {
    if options.work_release.is_some() && (!options.native || options.artifact_only
        || options.runner.is_some() || options.harw_src.is_none()
        || compiled.unit.ir.role != harw_agent_dsl::roles::AgentRoleId::UserInterface)
    {
        return Err(CompileError::Other("native Work requires an explicit UIA build".into()));
    }
    // Compiled exposes two independent representations to library callers.
    // Refuse stale pairs before probing a runner or provisioning native builds.
    if crate::artifact_out::build_artifact(&compiled.unit)?.digest() != compiled.artifact.digest() {
        return Err(CompileError::Other(
            "compiled unit and packaged artifact disagree".into(),
        ));
    }

    let bundle = crate::artifact_out::bundle_of(&compiled.artifact)?;
    if bundle.header.transport != compiled.unit.transport {
        return Err(CompileError::Other(
            "package transport does not match the embedded manifest".into(),
        ));
    }
    let target = options
        .target
        .clone()
        .unwrap_or_else(|| env.host_target.clone());
    Ok((bundle, target))
}

/// Validate the same compiled pair and fixed checkout inputs as a native
/// build. This operation never discovers a toolchain or installs a binary.
pub(crate) fn check_work_product(
    env: &CompilerEnv, compiled: &Compiled, options: &BuildOptions,
) -> Result<native::WorkProductReport, CompileError> {
    let (bundle, target) = build_inputs(env, compiled, options)?;
    let release = options.work_release.ok_or_else(|| CompileError::Other(
        "product inspection requires an independent release".into(),
    ))?;
    let native = NativeBackend {
        env, harw_src: options.harw_src.as_deref(), target: &target, work_release: Some(release),
    };
    native.check_product(options.home_name.as_deref(), &compiled.artifact, &bundle)
}

/// Runs the chosen backend for a compiled agent and installs the result.
///
/// # Errors
/// Backend errors ([`CompileError::RunnerNotFound`],
/// [`CompileError::RunnerIncompatible`], [`CompileError::ToolchainMissing`],
/// [`CompileError::SourcesMissing`], [`CompileError::CargoFailed`]) and I/O.
pub fn build(
    env: &CompilerEnv,
    compiled: &Compiled,
    options: &BuildOptions,
    probe: &dyn RunnerProbe,
    progress: &mut dyn FnMut(&str),
) -> Result<BuildReport, CompileError> {
    let (bundle, target) = build_inputs(env, compiled, options)?;
    let ir = &compiled.unit.ir;
    let name = ir.binary.name.clone();
    let digest = compiled.artifact.digest().to_hex();
    let interfaces: Vec<String> = ir
        .binary
        .interfaces
        .iter()
        .map(|interface| interface.as_str().to_owned())
        .collect();
    let features = required_features(compiled);
    let backend = if options.artifact_only {
        BackendKind::ArtifactOnly
    } else if options.native {
        BackendKind::Native
    } else {
        BackendKind::Artifact
    };
    let now = time::OffsetDateTime::now_utc();
    let mut record = BuildRecord {
        schema: BUILD_RECORD_SCHEMA.to_owned(),
        name: name.clone(),
        definition_id: ir.id.to_string(),
        version: ir.version.0.to_string(),
        artifact_digest: digest.clone(),
        executable_digest: None,
        snapshot: ir
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.digest.clone())
            .unwrap_or_default(),
        source_snapshot: compiled.unit.source_snapshot.clone(),
        interfaces: interfaces.clone(),
        harw_version: HARW_VERSION.to_owned(),
        built_at: now
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default(),
        built_at_unix: now.unix_timestamp(),
        sequence: 0,
        backend: backend.as_str().to_owned(),
        target: target.clone(),
        local: None,
        file: if backend == BackendKind::ArtifactOnly {
            format!("{name}.harwa")
        } else {
            name.clone()
        },
    };
    let bin = BinDir::new(env.bin_dir());
    let mut report = BuildReport {
        name: name.clone(),
        definition_id: record.definition_id.clone(),
        version: record.version.clone(),
        backend,
        target: target.clone(),
        artifact_digest: digest,
        snapshot: record.snapshot.clone(),
        interfaces,
        features: features.iter().cloned().collect(),
        installed: InstalledVersion {
            dir_name: String::new(),
            dir: PathBuf::new(),
            file: PathBuf::new(),
            record: record.clone(),
            current: false,
        },
        package: Vec::new(),
        output: None,
        runner: None,
        native: None,
        gc: None,
        pruned_versions: Vec::new(),
        notes: Vec::new(),
    };

    let (bytes, executable) = match backend {
        BackendKind::ArtifactOnly => (compiled.artifact.to_bytes(), false),
        BackendKind::Artifact => {
            let runner = locate_runner(env, options.runner.as_deref(), &target)?;
            progress(&format!(
                "runner: {} ({:?})",
                runner.path.display(),
                runner.source
            ));
            let bound = crate::artifact_out::requires_bound_runner(&bundle);
            let runner_bytes = std::fs::read(&runner.path)
                .map_err(CompileError::io(format!("read {}", runner.path.display())))?;
            let capabilities = if bound {
                runner::probe_image(probe, &runner_bytes)?
            } else {
                probe.capabilities(&runner.path)?
            };
            // Nur die Tool-Provider: `required_features` enthält zusätzlich die
            // Interfaces (Cargo-Features des nativen Builds), die der Runner
            // unter `interfaces` meldet und `problems` getrennt prüft.
            let transport_feature = compiled
                .unit
                .transport
                .and_then(|m| m.profile.cargo_feature());
            let feature_list: Vec<String> = compiled
                .unit
                .features
                .iter()
                .filter(|feature| Some(feature.as_str()) != transport_feature)
                .cloned()
                .collect();
            let mut problems = capabilities.problems(&report.interfaces, &feature_list);
            problems.extend(
                capabilities.persona_problem(crate::artifact_out::requires_persona_ir(&bundle)),
            );
            let reads_persona_fields = crate::artifact_out::requires_persona_fields_ir(&bundle);
            problems.extend(capabilities.persona_fields_problem(reads_persona_fields));
            let reads_selection = crate::artifact_out::requires_selection_ir(&bundle);
            problems.extend(capabilities.selection_problem(reads_selection));
            problems.extend(capabilities.binding_problem(
                bound, bundle.agents.len() > 1, &target,
            ));
            if let Some(problem) = compiled
                .unit
                .transport
                .and_then(|manifest| capabilities.transport_problem(manifest))
            {
                problems.push(problem);
            }
            if !problems.is_empty() {
                return Err(CompileError::RunnerIncompatible {
                    runner: runner.path.clone(),
                    reason: problems.join("; "),
                });
            }
            report.notes.extend(capabilities.version_note());
            let binary = append_to_executable(&runner_bytes, &compiled.artifact);
            // The same check the runner does at startup.
            EmbeddedArtifact::from_executable_bytes(&binary)?;
            report.runner = Some(runner);
            (binary, true)
        }
        BackendKind::Native => {
            let native = NativeBackend {
                env,
                harw_src: options.harw_src.as_deref(),
                work_release: options.work_release,
                target: &target,
            };
            let flavor = if ir.role == harw_agent_dsl::roles::AgentRoleId::UserInterface {
                NativeFlavor::Harw
            } else {
                NativeFlavor::Runner
            };
            progress(&format!("native flavor: {flavor:?}"));
            if let Some(home) = options
                .home_name
                .as_deref()
                .filter(|_| flavor == NativeFlavor::Harw)
            {
                let path = harw_home::paths::named_home_dir(home)
                    .map_or_else(|_| format!("~/.{home}"), |path| path.display().to_string());
                progress(&format!(
                    "the personalized harw will use its own home {path}"
                ));
                report
                    .notes
                    .push(format!("home of the personalized harw: {path}"));
            }
            let output = native.build(
                flavor,
                options.home_name.as_deref(),
                &name,
                &record.definition_id,
                &record.version,
                &compiled.artifact,
                &features,
                progress,
            )?;
            let bytes = std::fs::read(&output.binary).map_err(CompileError::io(format!(
                "read {}",
                output.binary.display()
            )))?;
            let bytes = append_to_executable(&bytes, &compiled.artifact);
            EmbeddedArtifact::from_executable_bytes(&bytes)?;
            report.native = Some(output);
            (bytes, true)
        }
    };

    std::fs::create_dir_all(bin.root())
        .map_err(CompileError::io(format!("create {}", bin.root().display())))?;
    if executable {
        record.executable_digest = Some(harw_agent_artifact::ArtifactDigest::of(&bytes).to_hex());
    }
    let mut profile_to_install = None;
    let packaged = compiled
        .unit
        .transport
        .filter(|_| executable)
        .and_then(|manifest| {
            package::package_flavor(manifest.profile).map(|wanted| (manifest.profile, wanted))
        });
    if let Some((profile, wanted)) = packaged {
        let flavor = report
            .native
            .as_ref()
            .map_or(NativeFlavor::Runner, |native| native.flavor);
        // Never write a unit this executable cannot serve.
        if flavor == wanted && target.contains("-linux-") && !target.contains("android") {
            profile_to_install = Some(profile);
        } else {
            let wanted = match wanted {
                NativeFlavor::Harw => "harw",
                NativeFlavor::Runner => "runner",
            };
            report.notes.push(format!(
                "no install files for transport profile {profile}: it needs a Linux build of the {wanted} flavor"
            ));
        }
    }

    let output = if let Some(output) = &options.output {
        let path = output_path(env, output, &record.file);
        // A caller-supplied output may alias a managed binary or receipt.
        // Reject the store, even through a parent symlink. Replace external
        // files atomically so that a hard link cannot truncate another inode.
        let parent = path
            .parent()
            .ok_or_else(|| CompileError::Other("invalid output".into()))?
            .canonicalize()
            .map_err(CompileError::io("resolve output directory"))?;
        let store = bin
            .root()
            .canonicalize()
            .map_err(CompileError::io("resolve bin directory"))?;
        if parent.starts_with(store) || path.is_symlink() {
            return Err(CompileError::Other("output aliases the bin directory or a symlink".into()));
        }
        let temp = tempfile::NamedTempFile::new_in(&parent)
            .map_err(CompileError::io("stage output"))?;
        if executable {
            write_executable(temp.path(), &bytes)?;
        } else {
            std::fs::write(temp.path(), &bytes)
                .map_err(CompileError::io(format!("write {}", path.display())))?;
        }
        Some((temp, path))
    } else {
        None
    };

    let make_current = executable && target == env.host_target;
    (report.installed, report.package) =
        bin.install_package(&record, &bytes, executable, make_current, profile_to_install)?;
    progress(&format!("installed {}", report.installed.file.display()));

    if let Some((temp, path)) = output {
        temp.persist(&path).map_err(|e| {
            CompileError::io("installed version but failed to publish output")(e.error)
        })?;
        progress(&format!("copied to {}", path.display()));
        report.output = Some(path);
    }

    if let Some(native) = &report.native {
        let settings = AgentCompilerSettings::load(env);
        let gc = collect_garbage(
            &env.build_cache_dir(),
            &GcPolicy::automatic(settings.max_bytes()),
            std::slice::from_ref(&native.crate_dir),
            std::slice::from_ref(&native.binary),
            unix_now(),
        )?;
        for stale in stale_runner_dirs(env) {
            let _ = std::fs::remove_dir_all(&stale);
            report.notes.push(format!(
                "removed runner of another harw version: {}",
                stale.display()
            ));
        }
        if let Some(keep) = settings.keep_versions {
            report.pruned_versions = bin.prune_versions(&name, keep, false)?;
        }
        report.gc = Some(gc);
    }
    Ok(report)
}

/// `-o`: a directory gets the file name appended; relative paths resolve
/// against the working directory.
#[must_use]
pub fn output_path(env: &CompilerEnv, output: &Path, file_name: &str) -> PathBuf {
    let path = env.resolve(output);
    if path.is_dir() {
        path.join(file_name)
    } else {
        path
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use harw_agent_artifact::{TRANSPORT_MANIFEST_VERSION, TransportManifest, TransportProfile};
    use harw_agent_dsl::Diagnostics;
    use harw_agent_dsl::diagnostics::SourceFile;
    use harw_agent_dsl::ids::DefinitionId;
    use harw_agent_dsl::ir_v2::{
        PERSONA_FIELDS_IR_CAPABILITY, PERSONA_IR_CAPABILITY, SELECTION_IR_CAPABILITY,
    };
    use harw_agent_dsl::layers::DefinitionLayer;
    use harw_agent_dsl::{LowerSources, compile_agent};

    use super::runner::{CAPABILITIES_SCHEMA, RunnerCapabilities};
    use super::*;
    use crate::artifact_out::build_artifact;
    use crate::unit::CompileUnit;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// A runner that announces exactly these features.
    struct Announces(&'static [&'static str]);

    impl RunnerProbe for Announces {
        fn capabilities(&self, _runner: &Path) -> Result<RunnerCapabilities, CompileError> {
            Ok(RunnerCapabilities {
                schema: CAPABILITIES_SCHEMA.to_owned(),
                runner_version: HARW_VERSION.to_owned(),
                target: "x".to_owned(),
                artifact_formats: vec![harw_agent_artifact::FORMAT_VERSION],
                ir_schema: harw_agent_dsl::AGENT_IR_SCHEMA.to_owned(),
                interfaces: vec!["cli".to_owned()],
                features: self.0.iter().map(|name| (*name).to_owned()).collect(),
                child_protocol: None,
                transport_manifest_versions: Vec::new(),
                transport_profiles: Vec::new(),
            })
        }
    }

    /// A runner compiled with exactly this transport profile.
    struct AnnouncesTransport(TransportProfile);

    impl RunnerProbe for AnnouncesTransport {
        fn capabilities(&self, runner: &Path) -> Result<RunnerCapabilities, CompileError> {
            let mut capabilities = Announces(&["core"]).capabilities(runner)?;
            capabilities.transport_manifest_versions = vec![TRANSPORT_MANIFEST_VERSION];
            capabilities.transport_profiles = vec![self.0.as_str().to_owned()];
            Ok(capabilities)
        }
    }

    fn compiled(body: &str) -> TestResult<Compiled> {
        compiled_as("worker", body)
    }

    fn compiled_as(role: &str, body: &str) -> TestResult<Compiled> {
        let files = vec![SourceFile::new(
            DefinitionLayer::UserGlobal,
            "agents/t/definition.toml",
            format!(
                "schema = \"harwness.agent/v1\"\nid = \"acme.agent.t@1\"\nversion = \"1.0.0\"\nrole = \"{role}\"\nspecialization = \"t\"\n\n{body}\n"
            ),
        )];
        let ir = compile_agent(
            &DefinitionId::parse("acme.agent.t@1")?,
            &LowerSources::new(&files),
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .map_err(|diagnostics| diagnostics.to_string())?;
        let unit = CompileUnit::new("t".to_owned(), ir, None, Arc::new(files));
        let artifact = build_artifact(&unit)?;
        Ok(Compiled {
            unit,
            diagnostics: Diagnostics::new(),
            artifact,
        })
    }

    #[test]
    fn a_stale_unit_cannot_relabel_a_valid_artifact() -> TestResult {
        let root = tempfile::tempdir()?;
        let env = CompilerEnv::isolated(root.path().join("home"), root.path().to_path_buf());
        let options = BuildOptions {
            artifact_only: true,
            ..BuildOptions::default()
        };
        let probe = Announces(&["core"]);
        let mut product = compiled("")?;
        product.unit.transport = Some(TransportManifest::new(TransportProfile::AgentOutbound));
        let result = build(&env, &product, &options, &probe, &mut |_| {});
        assert!(matches!(result, Err(CompileError::Other(ref message))
            if message == "compiled unit and packaged artifact disagree"));
        assert!(!env.bin_dir().exists());
        product.artifact = build_artifact(&product.unit)?;
        let report = build(&env, &product, &options, &probe, &mut |_| {})?;
        assert_eq!(report.artifact_digest, product.artifact.digest().to_hex());
        Ok(())
    }

    #[test]
    fn a_changed_file_is_detected_even_when_the_root_snapshot_matches() -> TestResult {
        let root = tempfile::tempdir()?;
        let env = CompilerEnv::isolated(root.path().join("home"), root.path().to_path_buf());
        let mut product = compiled("")?;
        product.unit.put_file("knowledge", "knowledge/x.md".into(), b"A".to_vec());
        product.artifact = build_artifact(&product.unit)?;
        product.unit.put_file("knowledge", "knowledge/x.md".into(), b"B".to_vec());
        let options = BuildOptions {
            artifact_only: true,
            ..BuildOptions::default()
        };
        let result = build(&env, &product, &options, &Announces(&[]), &mut |_| {});
        assert!(matches!(result, Err(CompileError::Other(ref message))
            if message == "compiled unit and packaged artifact disagree"));
        assert!(!env.bin_dir().exists());
        Ok(())
    }

    #[test]
    fn test_build_refuses_a_runner_that_does_not_read_the_selection_fields() -> TestResult {
        let root = tempfile::tempdir()?;
        let env = CompilerEnv::isolated(root.path().join("home"), root.path().to_path_buf());
        let runner = root.path().join("runner");
        std::fs::write(&runner, b"test runner")?;
        let options = BuildOptions {
            runner: Some(runner),
            ..BuildOptions::default()
        };
        let old = Announces(&["core"]);
        let selecting = compiled("[selection]\ngeneric = true\n")?;
        let refused = build(&env, &selecting, &options, &old, &mut |_| {});
        let Err(CompileError::RunnerIncompatible { reason, .. }) = refused else {
            return Err("an older runner must be refused".into());
        };
        assert_eq!(
            reason,
            "it does not read the agent selection and pass-on fields"
        );
        assert!(!env.bin_dir().exists(), "nothing is installed");

        let current = Announces(&["core", SELECTION_IR_CAPABILITY]);
        let report = build(&env, &selecting, &options, &current, &mut |_| {})?;
        assert!(report.installed.file.is_file());
        assert!(
            !report
                .features
                .iter()
                .any(|feature| feature == SELECTION_IR_CAPABILITY),
            "an IR capability is no provider feature"
        );
        // An agent without the fields still builds with the older runner.
        build(&env, &compiled("")?, &options, &old, &mut |_| {})?;
        Ok(())
    }

    #[test]
    fn test_build_refuses_a_runner_that_does_not_read_the_later_persona_fields() -> TestResult {
        let root = tempfile::tempdir()?;
        let env = CompilerEnv::isolated(root.path().join("home"), root.path().to_path_buf());
        let runner = root.path().join("runner");
        std::fs::write(&runner, b"test runner")?;
        let options = BuildOptions {
            runner: Some(runner),
            ..BuildOptions::default()
        };
        let old = Announces(&["core", PERSONA_IR_CAPABILITY]);
        let localized = compiled_as(
            "user-interface",
            "[persona.by_language.de]\nform_of_address = \"Freundin\"\n",
        )?;
        let refused = build(&env, &localized, &options, &old, &mut |_| {});
        let Err(CompileError::RunnerIncompatible { reason, .. }) = refused else {
            return Err("an older runner must be refused".into());
        };
        assert_eq!(
            reason,
            "it does not read persona values per language or reflection bindings"
        );
        assert!(!env.bin_dir().exists(), "nothing is installed");

        let current = Announces(&["core", PERSONA_IR_CAPABILITY, PERSONA_FIELDS_IR_CAPABILITY]);
        let report = build(&env, &localized, &options, &current, &mut |_| {})?;
        assert!(report.installed.file.is_file());
        assert!(
            !report
                .features
                .iter()
                .any(|feature| feature == PERSONA_FIELDS_IR_CAPABILITY),
            "an IR capability is no provider feature"
        );
        // A persona without the fields still builds with the older runner.
        let general = compiled_as(
            "user-interface",
            "[persona.identity]\nform_of_address = \"Freundin\"\n",
        )?;
        build(&env, &general, &options, &old, &mut |_| {})?;
        Ok(())
    }

    #[test]
    fn test_install_files_need_the_flavor_and_target_of_the_profile() -> TestResult {
        let root = tempfile::tempdir()?;
        let env = CompilerEnv::isolated(root.path().join("home"), root.path().to_path_buf());
        let runner = root.path().join("runner");
        std::fs::write(&runner, b"test runner")?;
        let run = |profile: TransportProfile,
                   target: &str,
                   artifact_only: bool|
         -> TestResult<BuildReport> {
            let mut profiled = compiled("")?;
            profiled.unit.transport = Some(TransportManifest::new(profile));
            profiled.artifact = build_artifact(&profiled.unit)?;
            let options = BuildOptions {
                runner: Some(runner.clone()),
                target: Some(target.to_owned()),
                artifact_only,
                ..BuildOptions::default()
            };
            let probe = AnnouncesTransport(profile);
            Ok(build(&env, &profiled, &options, &probe, &mut |_| {})?)
        };
        let linux = "x86_64-unknown-linux-gnu";

        let mut mismatched = compiled("")?;
        mismatched.unit.transport = Some(TransportManifest::new(TransportProfile::AgentOutbound));
        let options = BuildOptions {
            artifact_only: true,
            ..BuildOptions::default()
        };
        assert!(build(&env, &mismatched, &options, &Announces(&["core"]), &mut |_| {}).is_err());
        assert!(!env.bin_dir().exists());

        let worker = run(TransportProfile::AgentOutbound, linux, false)?;
        let dir = worker.installed.dir.join("package");
        assert_eq!(
            worker.package,
            [
                dir.join("harw-eop-agent-outbound.service"),
                dir.join("harw-eop-agent-outbound.sysusers.conf"),
                dir.join("Containerfile"),
            ]
        );
        assert!(worker.package.iter().all(|path| path.is_file()));

        // A gateway needs the personalized harw, not the runner.
        let gateway = run(TransportProfile::ClientGateway, linux, false)?;
        assert!(gateway.package.is_empty());
        assert!(!gateway.installed.dir.join("package").exists());
        let note = "no install files for transport profile client-gateway: it needs a Linux build of the harw flavor";
        assert!(gateway.notes.iter().any(|line| line == note));

        let android = run(TransportProfile::AgentPeer, "aarch64-linux-android", false)?;
        assert!(android.package.is_empty());
        if env.host_target != android.target {
            assert!(!android.installed.current);
            assert!(BinDir::new(env.bin_dir())
                .set_current(&android.name, &android.installed.dir_name).is_err());
        }
        assert!(android.notes.iter().any(|line| line.contains("agent-peer")));

        for (profile, artifact_only) in [
            (TransportProfile::Offline, false),
            (TransportProfile::AgentOutbound, true),
        ] {
            let plain = run(profile, linux, artifact_only)?;
            assert!(plain.package.is_empty());
            assert!(!plain.notes.iter().any(|line| line.contains("install")));
        }
        std::fs::write(&worker.package[0], "replaced")?;
        assert!(run(TransportProfile::AgentOutbound, linux, false).is_err());
        Ok(())
    }
}
