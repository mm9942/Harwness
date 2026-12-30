//! End-to-end tests of the compiler over real built-in and bundled
//! definitions and small families in temporary layers. No cargo, no runner:
//! the artifact backend runs against a fake runner file and a stub probe.

use std::path::{Path, PathBuf};

use harw_agent_artifact::{Artifact, Bundle};
use harw_agent_compiler::backend::runner::{CAPABILITIES_SCHEMA, RunnerCapabilities, RunnerProbe};
use harw_agent_compiler::bin_dir::BinDir;
use harw_agent_compiler::commands::{AgentCommand, BuildArgs, CommandContext, run_command};
use harw_agent_compiler::graph::{GraphFormat, delegation_graph, render, rights_graph};
use harw_agent_compiler::render::render_diagnostics;
use harw_agent_compiler::scaffold::{ScaffoldRole, scaffold};
use harw_agent_compiler::testing::EchoStub;
use harw_agent_compiler::{
    AgentInput, CompileError, Compiled, Compiler, CompilerEnv, CompilerOptions, HARW_VERSION,
};
use harw_agent_dsl::ir_v2::Interface;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct FullRunner;

impl RunnerProbe for FullRunner {
    fn capabilities(&self, _runner: &Path) -> Result<RunnerCapabilities, CompileError> {
        Ok(RunnerCapabilities {
            schema: CAPABILITIES_SCHEMA.to_owned(),
            runner_version: HARW_VERSION.to_owned(),
            target: harw_agent_compiler::env::host_target(),
            artifact_formats: vec![harw_agent_artifact::FORMAT_VERSION],
            ir_schema: harw_agent_dsl::AGENT_IR_SCHEMA.to_owned(),
            interfaces: Interface::ALL
                .iter()
                .map(|i| i.as_str().to_owned())
                .collect(),
            // Wie `harw-agent-runner --capabilities`: Interfaces stehen nur
            // unter `interfaces`, nie unter `features`.
            features: harw_registry_defaults::capability_catalog::PROVIDER_FEATURES
                .iter()
                .map(|feature| (*feature).to_owned())
                .chain([harw_agent_dsl::ir_v2::BOUND_AGENT_IR_CAPABILITY.to_owned(),
                        harw_agent_dsl::ir_v2::SELECTION_IR_CAPABILITY.to_owned()])
                    .collect(),
            child_protocol: Some("harwness.agent-child/v2".to_owned()),
            transport_manifest_versions: Vec::new(),
            transport_profiles: Vec::new(),
        })
    }
}

/// An isolated harw home with the given definitions under `agents/<name>/`.
///
/// Also installs the real built-in defaults (`harw-registry-defaults`), as
/// the `harw` binary does at start.
fn home_with(
    definitions: &[(&str, &str)],
) -> Result<(tempfile::TempDir, CompilerEnv), Box<dyn std::error::Error>> {
    harw_registry_defaults::compiler_defaults::install();
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    for (name, text) in definitions {
        let dir = home.join("agents").join(name);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("definition.toml"), text)?;
    }
    std::fs::create_dir_all(&home)?;
    let env = CompilerEnv::isolated(home, root.path().to_path_buf());
    Ok((root, env))
}

fn compile(env: &CompilerEnv, name: &str) -> Result<Compiled, CompileError> {
    let mut compiler = Compiler::new(env.clone(), CompilerOptions::default())?;
    compiler.compile_input(&AgentInput::Name(name.to_owned()))
}

fn diagnostics_of(result: Result<Compiled, CompileError>) -> Result<Vec<String>, String> {
    match result {
        Ok(compiled) => Ok(compiled
            .diagnostics
            .codes()
            .iter()
            .map(|c| (*c).to_owned())
            .collect()),
        Err(CompileError::Diagnostics(diagnostics)) => Ok(diagnostics
            .codes()
            .iter()
            .map(|c| (*c).to_owned())
            .collect()),
        Err(other) => Err(other.to_string()),
    }
}

const WORKER: &str = "schema = \"harwness.agent/v1\"\nversion = \"1.0.0\"\nextends = { id = \"harwness.agent.worker-base@1\" }\nrole = \"worker\"\n";

fn worker(name: &str, body: &str) -> String {
    format!("id = \"acme.agent.{name}@1\"\nspecialization = \"{name}\"\n{WORKER}\n{body}\n")
}

#[test]
fn operator_transport_profile_reaches_artifact_and_requires_new_runner() -> TestResult {
    use harw_agent_artifact::{TransportManifest, TransportProfile};
    use harw_agent_compiler::backend::{BuildOptions, build};

    let (_root, env) = home_with(&[])?;
    let legacy = compile(&env, "evidence-critic")?;
    let mut compiler = Compiler::new(
        env.clone(),
        CompilerOptions {
            transport_profile: Some(TransportProfile::AgentOutbound),
            ..CompilerOptions::default()
        },
    )?;
    let profiled = compiler.compile_input(&AgentInput::Name("evidence-critic".to_owned()))?;
    let bundle = Bundle::from_artifact(&profiled.artifact)?;
    assert_eq!(
        bundle.header.transport,
        Some(TransportManifest::new(TransportProfile::AgentOutbound))
    );
    assert_ne!(profiled.artifact.digest(), legacy.artifact.digest());
    assert_eq!(profiled.unit.ir.requirements, legacy.unit.ir.requirements);
    assert!(profiled.unit.features.contains("eop-agent-outbound"));
    let runner = env.cwd.join("runner");
    std::fs::write(&runner, b"legacy runner")?;
    let result = build(
        &env,
        &profiled,
        &BuildOptions {
            runner: Some(runner),
            ..BuildOptions::default()
        },
        &FullRunner,
        &mut |_| {},
    );
    assert!(
        matches!(result, Err(CompileError::RunnerIncompatible { reason, .. })
        if reason.contains("embedded transport manifest"))
    );
    Ok(())
}

#[test]
fn test_evidence_critic_artifact_is_reproducible() -> TestResult {
    let (_root, env) = home_with(&[])?;
    let first = compile(&env, "evidence-critic")?;
    let mut later = Compiler::new(
        env.clone(),
        CompilerOptions {
            now: time::OffsetDateTime::UNIX_EPOCH,
            ..CompilerOptions::default()
        },
    )?;
    let second = later.compile_input(&AgentInput::Name("evidence-critic".to_owned()))?;
    assert_eq!(
        first.artifact.digest(),
        second.artifact.digest(),
        "same input, same digest"
    );
    assert_eq!(first.artifact.to_bytes(), second.artifact.to_bytes());
    // The artifact reads back and carries the snapshot of the compiled IR.
    let parsed = Artifact::from_bytes(&first.artifact.to_bytes())?;
    let ir = harw_agent_compiler::artifact_out::ir_from_artifact(&parsed)?;
    assert!(ir.verify_snapshot());
    assert!(
        ir.trace.is_empty(),
        "no trace (timestamps, paths) in the header"
    );
    Ok(())
}

#[test]
fn test_resolve_skills_embeds_and_hashes() -> TestResult {
    let (_root, env) = home_with(&[])?;
    let compiled = compile(&env, "evidence-critic")?;
    let entry = &compiled.unit.ir.skills.entries[0];
    assert_eq!(entry.name, "evidence-quality-review");
    let bundle = Bundle::from_artifact(&compiled.artifact)?;
    let root = bundle.header.root.clone();
    let skill = bundle
        .file(
            &compiled.artifact,
            &root,
            "skills/evidence-quality-review/instructions.md",
        )
        .ok_or("skill in the pool")?;
    let expected = harw_agent_artifact::ArtifactDigest::of(skill).to_hex();
    assert_eq!(entry.hash.as_deref(), Some(expected.as_str()));
    assert!(
        bundle
            .file(&compiled.artifact, &root, "instructions/system.md")
            .is_some()
    );
    let manifest = bundle
        .file(
            &compiled.artifact,
            &root,
            "skills/evidence-quality-review/skill.toml",
        )
        .ok_or("skill manifest in the pool")?;
    let manifest_text = std::str::from_utf8(manifest)?;
    let table: toml::Table = toml::from_str(manifest_text)?;
    assert_eq!(
        table.get("name").and_then(toml::Value::as_str),
        Some("evidence-quality-review"),
        "{manifest_text}"
    );
    Ok(())
}

#[test]
fn test_embedded_skill_bundle_builds_a_skill_index() -> TestResult {
    let (_root, env) = home_with(&[])?;
    let compiled = compile(&env, "evidence-critic")?;
    let bundle = Bundle::from_artifact(&compiled.artifact)?;
    let root = bundle.header.root.clone();
    let entry = bundle.root().ok_or("root entry")?;
    let mut refs: Vec<(String, String)> = Vec::new();
    for reference in &entry.payload_refs {
        if reference.kind != "skill" {
            continue;
        }
        let bytes = bundle
            .file(&compiled.artifact, &root, &reference.logical_path)
            .ok_or("skill payload in the pool")?;
        let text = std::str::from_utf8(bytes)?.to_owned();
        refs.push((reference.logical_path.clone(), text));
    }
    let refs_as_str_pairs: Vec<(&str, &str)> = refs
        .iter()
        .map(|(path, contents)| (path.as_str(), contents.as_str()))
        .collect();
    let index = harw_catalog::SkillIndex::build_with_bundle(&[], &refs_as_str_pairs);
    let indexed = index
        .get("evidence-quality-review")
        .ok_or("skill in the index built from the embedded bundle")?;
    let instructions = bundle
        .file(
            &compiled.artifact,
            &root,
            "skills/evidence-quality-review/instructions.md",
        )
        .ok_or("instructions in the pool")?;
    let expected = std::str::from_utf8(instructions)?;
    assert_eq!(
        indexed.snapshot().instructions,
        expected,
        "the index's instructions are the embedded instructions.md text"
    );
    Ok(())
}

#[test]
fn test_rights_check_rejects_widening_with_a_located_error() -> TestResult {
    let text = worker(
        "widener",
        "[tools]\nadmitted = [\n  \"fs.read\",\n  \"shell.exec\",\n]\n\n[spawn]\nmax_depth = 3\n",
    );
    let (_root, env) = home_with(&[("widener", &text)])?;
    let mut compiler = Compiler::new(env.clone(), CompilerOptions::default())?;
    let error = compiler
        .compile_input(&AgentInput::Name("widener".to_owned()))
        .err()
        .ok_or("widening must fail")?;
    let diagnostics = error.diagnostics().ok_or("diagnostics")?;
    let widening: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code == "HARW-BUILD-004")
        .collect();
    assert_eq!(widening.len(), 2, "shell.exec and the depth: {diagnostics}");
    let rendered = render_diagnostics(diagnostics.as_slice(), &compiler.sources().files);
    assert!(rendered.contains("error[HARW-BUILD-004]"), "{rendered}");
    assert!(
        rendered.contains("definition.toml:11:"),
        "file:line of the tool: {rendered}"
    );
    assert!(
        rendered.contains("\"shell.exec\","),
        "the excerpt: {rendered}"
    );
    assert!(
        rendered.contains("| ") && rendered.contains('^'),
        "the caret: {rendered}"
    );
    Ok(())
}

#[test]
fn test_validate_roles_reachable_prune_and_models() -> TestResult {
    let steward = "schema = \"harwness.agent/v1\"\nid = \"acme.agent.steward@1\"\nversion = \"1.0.0\"\nrole = \"agent-steward\"\nspecialization = \"steward\"\n";
    let unknown = worker("unknown", "[tools]\nadmitted = [\"fs.reed\"]\n");
    let prunable = worker(
        "prunable",
        "[tools]\nadmitted = [\"fs.read\", \"parent.message\"]\n\n[models]\nprovider = \"anthropic\"\nmodel = \"claude-sonnet-5\"\n",
    );
    let (_root, env) = home_with(&[
        ("steward", steward),
        ("unknown", &unknown),
        ("prunable", &prunable),
    ])?;
    assert!(diagnostics_of(compile(&env, "steward"))?.contains(&"HARW-BUILD-001".to_owned()));
    let codes = diagnostics_of(compile(&env, "unknown"))?;
    assert!(codes.contains(&"HARW-BUILD-003".to_owned()), "{codes:?}");

    let compiled = compile(&env, "prunable")?;
    assert_eq!(
        compiled.unit.ir.permissions.required_env,
        ["ANTHROPIC_API_KEY"],
        "ResolveModels adds the provider's credential"
    );
    assert!(compiled.diagnostics.contains_code("HARW-BUILD-010"));
    assert!(compiled.unit.providers.contains_key("fs"));
    assert!(compiled.unit.features.contains("tool-fs"));
    assert!(compiled.unit.features.contains("core"));
    Ok(())
}

#[test]
fn test_prune_drops_spawn_tools_of_a_worker() -> TestResult {
    let text = worker(
        "pruner",
        "[tools]\nadmitted = [\"fs.read\", \"agent.status\"]\n",
    );
    let (_root, env) = home_with(&[("pruner", &text)])?;
    // agent.status is outside the analyst ceiling too; the rights check
    // reports it first. The prune pass alone:
    let mut compiler = Compiler::new(env.clone(), CompilerOptions::default())?;
    let entry = match compiler.resolve(&AgentInput::Name("pruner".to_owned()))? {
        harw_agent_compiler::discovery::Target::Entry(entry) => entry,
        harw_agent_compiler::discovery::Target::Broken(_) => return Err("broken".into()),
    };
    let mut unit = compiler.front_end(&entry).map_err(|d| d.to_string())?;
    use harw_agent_compiler::passes::{Pass, PruneUnusedTools};
    let diagnostics = PruneUnusedTools.run(&mut unit);
    assert!(diagnostics.contains_code("HARW-BUILD-009"));
    assert_eq!(unit.ir.tools.admitted, ["fs.read"]);
    assert_eq!(unit.ir.permissions.tools, ["fs.read"]);
    assert_eq!(unit.pruned.len(), 1);
    Ok(())
}

const LEAD: &str = "schema = \"harwness.agent/v1\"\nid = \"acme.agent.lead@1\"\nversion = \"1.0.0\"\nextends = { id = \"harwness.agent.child-orchestrator-base@1\" }\nrole = \"child-orchestrator\"\nspecialization = \"lead\"\n\n[delegation]\ntargets = [\"reader\", \"writer\"]\n";

#[test]
fn test_child_closure_embeds_the_family_and_graphs_render() -> TestResult {
    let reader = worker(
        "reader",
        "[tools]\nadmitted = [\"fs.read\"]\n\n[spawn]\nmax_depth = 0\n",
    );
    let writer = worker(
        "writer",
        "[tools]\nadmitted = [\"fs.read\", \"fs.write\"]\n\n[spawn]\nmax_depth = 0\n",
    );
    let (_root, env) = home_with(&[("lead", LEAD), ("reader", &reader), ("writer", &writer)])?;
    let compiled = compile(&env, "lead")?;
    let names: Vec<&str> = compiled
        .unit
        .children
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(names, ["reader", "writer"]);
    assert!(compiled.unit.children[0].read_only);
    assert!(!compiled.unit.children[1].read_only);
    for child in ["reader", "writer"] {
        let child = compile(&env, child)?;
        assert!(
            child.unit.features.is_subset(&compiled.unit.features),
            "the shared executable must link every child's tool providers"
        );
    }
    let bundle = Bundle::from_artifact(&compiled.artifact)?;
    assert_eq!(
        bundle.agents.len(),
        3,
        "root plus two children, one entry each"
    );
    let writer = bundle
        .agents
        .get("acme.agent.writer@1")
        .ok_or("writer entry")?;
    assert_eq!(
        bundle.header.agents["acme.agent.writer@1"].snapshot,
        compiled.unit.children[1].snapshot
    );
    assert!(writer.children.is_empty());
    let root = bundle.root().ok_or("root entry")?;
    let links: Vec<&str> = root
        .children
        .iter()
        .map(|child| child.name.as_str())
        .collect();
    assert_eq!(links, ["reader", "writer"]);

    let graph = delegation_graph(&[&compiled]);
    let text = render(std::slice::from_ref(&graph), GraphFormat::Text);
    assert!(text.contains("└─delegation→ writer"), "{text}");
    let dot = render(std::slice::from_ref(&graph), GraphFormat::Dot);
    assert!(dot.contains("\"lead\" -> \"reader\""), "{dot}");
    let mermaid = render(std::slice::from_ref(&graph), GraphFormat::Mermaid);
    assert!(
        mermaid.contains("nlead -->|\"delegation\"| nwriter"),
        "{mermaid}"
    );
    let rights = render(&[rights_graph(&compiled)], GraphFormat::Text);
    assert!(
        rights.contains("base role analysis-orchestrator"),
        "{rights}"
    );
    Ok(())
}

#[test]
fn test_requirements_are_derived_and_unioned_over_the_family() -> TestResult {
    use harw_agent_dsl::ir_v2::{RequirementLevel, TargetSpec};

    let reader = worker(
        "reader",
        "[tools]\nadmitted = [\"fs.read\"]\n\n[spawn]\nmax_depth = 0\n",
    );
    let writer = worker(
        "writer",
        "[tools]\nadmitted = [\"fs.read\", \"fs.write\"]\n\n[spawn]\nmax_depth = 0\n",
    );
    let (_root, env) = home_with(&[("lead", LEAD), ("reader", &reader), ("writer", &writer)])?;
    let host = TargetSpec::from_triple(&env.host_target).ok_or("host triple")?;

    let reader = compile(&env, "reader")?;
    let own = &reader.unit.ir.requirements;
    assert!(!own.filesystem_write && !own.process_exec && !own.host_access);
    assert_eq!(own.sandbox.filesystem, RequirementLevel::NotNeeded);
    assert_eq!(own.targets, std::slice::from_ref(&host), "the build target");

    let lead = compile(&env, "lead")?;
    let family = &lead.unit.ir.requirements;
    assert!(
        family.filesystem_write,
        "the writer child's write is unioned"
    );
    assert_eq!(family.sandbox.filesystem, RequirementLevel::BestEffort);
    assert_eq!(family.targets, [host]);
    assert!(lead.unit.ir.verify_snapshot(), "requirements are hashed");

    // An explicit `--target` names that target.
    let mut cross = Compiler::new(
        env.clone(),
        CompilerOptions {
            target: Some("aarch64-apple-darwin".to_owned()),
            ..CompilerOptions::default()
        },
    )?;
    let cross = cross.compile_input(&AgentInput::Name("reader".to_owned()))?;
    assert_eq!(
        cross.unit.ir.requirements.targets,
        [TargetSpec {
            os: "macos".to_owned(),
            arch: Some("aarch64".to_owned()),
        }]
    );
    Ok(())
}

#[test]
fn test_child_cache_keeps_ancestry_and_depth_separate() -> TestResult {
    use harw_agent_compiler::passes::ChildResolver;

    let reader = worker("reader", "[spawn]\nmax_depth = 0\n");
    let writer = worker("writer", "[spawn]\nmax_depth = 0\n");
    let (_root, env) = home_with(&[("lead", LEAD), ("reader", &reader), ("writer", &writer)])?;
    let compiler = Compiler::new(env, CompilerOptions::default())?;
    let first = compiler.compile_child("lead", 1, &["root".to_owned()])?;
    assert!(first.children.iter().all(|child| child.depth == 2));
    let deeper =
        compiler.compile_child("lead", 2, &["another-root".to_owned(), "middle".to_owned()])?;
    assert!(deeper.children.iter().all(|child| child.depth == 3));
    assert!(
        compiler
            .compile_child("lead", 1, &["reader".to_owned()])
            .is_err(),
        "a successful cache entry must not hide a cycle in another ancestry"
    );
    Ok(())
}

#[test]
fn test_child_may_not_exceed_the_parent_budget() -> TestResult {
    // Within its own ceiling (analyst: 120000 tokens) ...
    let greedy = worker(
        "greedy",
        "[tools]\nadmitted = [\"fs.read\"]\n\n[spawn]\nmax_depth = 0\n\n[spawn.budget]\nmax_tokens = 80000\n",
    );
    // ... but above what its parent can pass down.
    let lead = format!(
        "{}\n[patch.spawn.budget]\nmax_tokens = {{ min = 50000 }}\n",
        LEAD.replace("[\"reader\", \"writer\"]", "[\"greedy\"]")
    );
    let (_root, env) = home_with(&[("lead", &lead), ("greedy", &greedy)])?;
    let codes = diagnostics_of(compile(&env, "lead"))?;
    assert!(codes.contains(&"HARW-BUILD-013".to_owned()), "{codes:?}");
    Ok(())
}

#[test]
fn test_scaffolded_worker_checks_clean() -> TestResult {
    let (_root, env) = home_with(&[])?;
    let dir = env.home.join("agents").join("fresh");
    scaffold(&dir, "fresh", ScaffoldRole::Worker, None)?;
    let compiled = compile(&env, "fresh")?;
    assert!(!compiled.diagnostics.has_errors());
    assert_eq!(compiled.unit.ir.binary.name, "fresh");
    Ok(())
}

#[test]
fn test_build_install_versions_use_and_inspect() -> TestResult {
    let (_root, env) = home_with(&[])?;
    let runner = env.home.join("fake-runner");
    std::fs::write(&runner, b"#!/bin/sh\necho fake runner\n")?;
    let out_dir = tempfile::tempdir()?;
    let mut progress = |_: &str| {};
    let mut ctx = CommandContext {
        env: env.clone(),
        probe: &FullRunner,
        case_runner: &EchoStub,
        progress: &mut progress,
    };
    let args = BuildArgs {
        target: "evidence-critic".to_owned(),
        interfaces: Some(vec![Interface::Cli, Interface::Mcp]),
        runner: Some(runner.clone()),
        output: Some(out_dir.path().to_path_buf()),
        ..BuildArgs::default()
    };
    let output = run_command(&mut ctx, AgentCommand::Build(args.clone()));
    assert_eq!(output.exit_code, 0, "{}", output.text);
    let installed = env.bin_dir().join("evidence-critic");
    assert!(
        installed.is_file(),
        "default install path ~/.harw/bin/<name>"
    );
    assert!(
        out_dir.path().join("evidence-critic").is_file(),
        "-o copies as well"
    );

    // A second build with other interfaces is another version.
    let mut second = args;
    second.interfaces = Some(vec![Interface::Cli]);
    second.output = None;
    let output = run_command(&mut ctx, AgentCommand::Build(second));
    assert_eq!(output.exit_code, 0, "{}", output.text);
    let bin = BinDir::new(env.bin_dir());
    let versions = bin.versions("evidence-critic")?;
    assert_eq!(versions.len(), 2);
    assert!(versions[1].current);

    // `use` switches back to the first one.
    let output = run_command(
        &mut ctx,
        AgentCommand::Use {
            name: "evidence-critic".to_owned(),
            version: versions[0].record.artifact_digest[..8].to_owned(),
        },
    );
    assert_eq!(output.exit_code, 0, "{}", output.text);
    assert_eq!(
        bin.current("evidence-critic").map(|v| v.dir_name),
        Some(versions[0].dir_name.clone())
    );

    // `inspect` by installed name reads the embedded artifact.
    let output = run_command(
        &mut ctx,
        AgentCommand::Inspect {
            target: "evidence-critic".to_owned(),
        },
    );
    assert_eq!(output.exit_code, 0, "{}", output.text);
    assert!(
        output.text.contains("harwness.agent.evidence-critic@1"),
        "{}",
        output.text
    );
    assert!(
        output.text.contains("evidence-quality-review"),
        "{}",
        output.text
    );
    assert_eq!(
        output.json["skills"][0]["verified"],
        serde_json::json!(true)
    );
    assert_eq!(output.json["container"], serde_json::json!("binary"));
    Ok(())
}

#[test]
fn test_missing_runner_is_a_clear_error() -> TestResult {
    let (_root, env) = home_with(&[])?;
    let mut progress = |_: &str| {};
    let mut ctx = CommandContext {
        env,
        probe: &FullRunner,
        case_runner: &EchoStub,
        progress: &mut progress,
    };
    let output = run_command(
        &mut ctx,
        AgentCommand::Build(BuildArgs {
            target: "evidence-critic".to_owned(),
            ..BuildArgs::default()
        }),
    );
    assert_eq!(output.exit_code, 1);
    assert!(output.text.contains("--artifact-only"), "{}", output.text);
    assert!(output.text.contains("make install"), "{}", output.text);
    Ok(())
}

#[test]
fn test_check_explain_and_fmt_commands() -> TestResult {
    let broken = "schema = \"harwness.agent/v1\"\nid = \"acme.agent.b@1\"\nversion = \"1.0.0\"\nrole = \"worker\"\nspecialization = \"b\"\n\n[tools]\nadmitted = [\"fs read\"]\n";
    let (_root, env) = home_with(&[("b", broken)])?;
    let mut progress = |_: &str| {};
    let mut ctx = CommandContext {
        env: env.clone(),
        probe: &FullRunner,
        case_runner: &EchoStub,
        progress: &mut progress,
    };
    let output = run_command(
        &mut ctx,
        AgentCommand::Check {
            targets: vec!["b".to_owned()],
        },
    );
    assert_eq!(output.exit_code, 1);
    assert!(output.text.contains("HARW-TOOL-003"), "{}", output.text);
    assert!(
        output.text.contains("definition.toml:8:"),
        "{}",
        output.text
    );

    let output = run_command(
        &mut ctx,
        AgentCommand::Explain {
            target: "HARW-TOOL-003".to_owned(),
            field: None,
        },
    );
    assert_eq!(output.exit_code, 0);
    assert!(output.text.contains("Fix: "), "{}", output.text);

    let output = run_command(
        &mut ctx,
        AgentCommand::Explain {
            target: "evidence-critic".to_owned(),
            field: Some("tool:fs.read".to_owned()),
        },
    );
    assert_eq!(output.exit_code, 0, "{}", output.text);
    assert!(output.text.contains("admitted"), "{}", output.text);
    assert!(output.text.contains("provider `fs`"), "{}", output.text);

    let path: PathBuf = env.home.join("agents").join("b").join("definition.toml");
    let output = run_command(
        &mut ctx,
        AgentCommand::Fmt {
            paths: vec![path.clone()],
            check: false,
        },
    );
    assert_eq!(output.exit_code, 0, "{}", output.text);
    let once = std::fs::read_to_string(&path)?;
    let output = run_command(
        &mut ctx,
        AgentCommand::Fmt {
            paths: vec![path.clone()],
            check: true,
        },
    );
    assert_eq!(
        output.exit_code, 0,
        "formatted files pass --check: {}",
        output.text
    );
    assert_eq!(std::fs::read_to_string(&path)?, once);
    Ok(())
}

#[test]
fn test_children_sharing_a_skill_store_it_once() -> TestResult {
    let with_skill = |name: &str| {
        format!(
            "id = \"acme.agent.{name}@1\"\nspecialization = \"{name}\"\nskills = [\"evidence-quality-review\"]\n{WORKER}\n[tools]\nadmitted = [\"fs.read\"]\n\n[spawn]\nmax_depth = 0\n"
        )
    };
    let (_root, env) = home_with(&[
        ("lead", LEAD),
        ("reader", &with_skill("reader")),
        ("writer", &with_skill("writer")),
    ])?;
    let compiled = compile(&env, "lead")?;
    let bundle = Bundle::from_artifact(&compiled.artifact)?;
    let stats = bundle.pool_stats();
    let is_instructions = |reference: &&harw_agent_artifact::PayloadRef| {
        reference.kind == "skill" && reference.logical_path.ends_with("/instructions.md")
    };
    let is_manifest = |reference: &&harw_agent_artifact::PayloadRef| {
        reference.kind == "skill" && reference.logical_path.ends_with("/skill.toml")
    };
    let instructions_refs = bundle
        .agents
        .values()
        .flat_map(|entry| entry.payload_refs.iter())
        .filter(is_instructions)
        .count();
    assert_eq!(instructions_refs, 2, "both children reference the skill");
    let instructions_blobs: std::collections::BTreeSet<_> = bundle
        .agents
        .values()
        .flat_map(|entry| entry.payload_refs.iter())
        .filter(is_instructions)
        .map(|reference| reference.blake3)
        .collect();
    assert_eq!(instructions_blobs.len(), 1, "stored once");
    let manifest_refs = bundle
        .agents
        .values()
        .flat_map(|entry| entry.payload_refs.iter())
        .filter(is_manifest)
        .count();
    assert_eq!(manifest_refs, 2, "both children reference the manifest");
    let manifest_blobs: std::collections::BTreeSet<_> = bundle
        .agents
        .values()
        .flat_map(|entry| entry.payload_refs.iter())
        .filter(is_manifest)
        .map(|reference| reference.blake3)
        .collect();
    assert_eq!(manifest_blobs.len(), 1, "identical manifest is stored once");
    assert!(stats.saved_bytes() > 0);

    // inspect shows the refs per agent and the savings.
    let artifact_file = env.home.join("lead.harwa");
    std::fs::write(&artifact_file, compiled.artifact.to_bytes())?;
    let report = harw_agent_compiler::inspect::inspect_path(&artifact_file, None)?;
    let text = report.text();
    assert!(text.contains("einzigartig"), "{text}");
    assert!(text.contains("  requirements:\n"), "{text}");
    assert!(text.contains("    targets:    "), "{text}");
    assert!(text.contains("    sandbox:    filesystem="), "{text}");
    assert!(text.contains("gespart"), "{text}");
    assert!(
        text.contains("skill skills/evidence-quality-review/instructions.md"),
        "{text}"
    );
    assert_eq!(report.agents.len(), 3);
    Ok(())
}

#[test]
fn owner_persona_round_trips_in_a_compiled_uia_bundle() -> TestResult {
    use harw_agent_compiler::{
        artifact_out::{entry_ir, header_value, ir_from_artifact},
        backend::{BuildOptions, build},
    };
    use harw_agent_dsl::{ExecutableAgentIr, ir_v2::PERSONA_IR_CAPABILITY, roles::AgentRoleId};

    struct PersonaAwareRunner;
    impl RunnerProbe for PersonaAwareRunner {
        fn capabilities(&self, runner: &Path) -> Result<RunnerCapabilities, CompileError> {
            let mut capabilities = FullRunner.capabilities(runner)?;
            capabilities.features.push(PERSONA_IR_CAPABILITY.to_owned());
            Ok(capabilities)
        }
    }

    let source = r#"
schema = "harwness.agent/v1"
id = "user.agent.persona-example@1"
version = "1.0.0"
role = "user-interface"
specialization = "terminal-ui"
name = "Persona fixture"
"#;
    let persona = r#"
[persona.identity]
self_description = "synthetic private presentation canary"
pronouns = ["they", "them"]
"#;
    let authored = format!("{source}{persona}");
    let (_root, env) = home_with(&[("persona-example", &authored)])?;
    let compiled = compile(&env, "persona-example")?;
    let artifact = Artifact::from_bytes(&compiled.artifact.to_bytes())?;
    let bundle = Bundle::from_artifact(&artifact)?;
    let root = ir_from_artifact(&artifact)?;
    assert!(root.verify_snapshot());
    assert!(root.persona.is_some());
    assert_eq!(root.persona, compiled.unit.ir.persona);
    assert_eq!(
        entry_ir(&bundle, &bundle.header.root)?.persona,
        root.persona
    );
    let view = ExecutableAgentIr::from(&root);
    assert_eq!(view.persona(), root.persona.as_ref());
    assert!(
        !root
            .instructions
            .text
            .contains("synthetic private presentation canary")
    );
    let digest = root.snapshot.clone();
    let mut invalid = root.clone();
    invalid.schema = "harwness.agent-ir/v99".to_owned();
    let invalid = invalid.with_snapshot();
    assert_ne!(invalid.snapshot, digest);
    assert!(!invalid.verify_snapshot());
    assert!(header_value(&invalid).is_err());
    let invalid_bundle = harw_agent_artifact::BundleBuilder::new(harw_agent_artifact::AgentInput {
        id: invalid.id.to_string(),
        name: "future-schema".to_owned(),
        ir: serde_json::to_value(&invalid)?,
        files: Vec::new(),
        children: Vec::new(),
    })
    .build()?;
    assert!(ir_from_artifact(&invalid_bundle).is_err());
    let mut invalid = root.clone();
    invalid.role = AgentRoleId::Worker;
    assert!(header_value(&invalid.with_snapshot()).is_err());

    std::fs::write(
        env.home.join("agents/persona-example/definition.toml"),
        source,
    )?;
    let plain = compile(&env, "persona-example")?;
    assert!(plain.unit.ir.persona.is_none());
    assert_eq!(root.instructions, plain.unit.ir.instructions);
    assert_eq!(root.permissions, plain.unit.ir.permissions);
    let mut stripped = root;
    stripped.persona = None;
    assert!(!stripped.verify_snapshot());
    assert_eq!(stripped.canonical_json(), plain.unit.ir.canonical_json());
    assert_ne!(artifact.digest(), plain.artifact.digest());

    let runner = env.cwd.join("runner");
    std::fs::write(&runner, b"test runner")?;
    let options = BuildOptions {
        runner: Some(runner),
        ..BuildOptions::default()
    };
    assert!(
        matches!(build(&env, &compiled, &options, &FullRunner, &mut |_| {}),
        Err(CompileError::RunnerIncompatible { reason, .. }) if reason.contains("typed UIA persona"))
    );
    build(&env, &plain, &options, &FullRunner, &mut |_| {})?;
    build(&env, &compiled, &options, &PersonaAwareRunner, &mut |_| {})?;

    use harw_agent_compiler::backend::native::{NativeFlavor, NativeSpec, native_crate};
    assert!(bundle.header.transport.is_none());
    let mut native = NativeSpec {
        flavor: NativeFlavor::Harw,
        binary: "harw-persona-fixture".to_owned(),
        definition_id: compiled.unit.ir.id.to_string(),
        home_name: Some("persona-fixture".to_owned()),
        version: compiled.unit.ir.version.0.to_string(),
        harw_src: env.cwd.clone(),
        features: Default::default(),
        transport: None,
        artifact: artifact.to_bytes(),
    };
    for flavor in [NativeFlavor::Harw, NativeFlavor::Runner] {
        native.flavor = flavor;
        let output = native_crate(&native);
        assert!(
            output
                .text("Cargo.toml")
                .ok_or("generated manifest")?
                .contains("harw-agent-dsl")
        );
        assert!(
            output
                .text("src/main.rs")
                .ok_or("generated main")?
                .contains("harw_agent_dsl::ir_v2::PERSONA_IR_CAPABILITY")
        );
    }
    native.artifact = plain.artifact.to_bytes();
    let legacy = native_crate(&native);
    assert!(
        !legacy
            .text("Cargo.toml")
            .ok_or("legacy manifest")?
            .contains("harw-agent-dsl")
    );
    assert!(
        !legacy
            .text("src/main.rs")
            .ok_or("legacy main")?
            .contains("PERSONA_IR_CAPABILITY")
    );

    #[cfg(unix)]
    {
        let runner = env
            .home_runner_dir(&env.host_target)
            .join("harw-agent-runner");
        std::fs::create_dir_all(runner.parent().ok_or("test runner parent")?)?;
        harw_agent_artifact::write_executable(&runner, b"#!/bin/sh\nexit 3\n")?;
        let saved = env.cwd.join("persona.harwa");
        std::fs::write(&saved, artifact.to_bytes())?;
        let run = |probe: &dyn RunnerProbe, saved: &Path| {
            run_command(
                &mut CommandContext {
                    env: env.clone(),
                    probe,
                    case_runner: &EchoStub,
                    progress: &mut |_| {},
                },
                AgentCommand::Run {
                    target: saved.display().to_string(),
                    prompt: None,
                },
            )
        };
        let rejected = run(&FullRunner, &saved);
        assert_eq!(rejected.json["error"], "runner-incompatible");
        assert!(rejected.text.contains("typed UIA persona"));
        assert_eq!(run(&PersonaAwareRunner, &saved).exit_code, 3);
        let legacy = env.cwd.join("legacy.harwa");
        std::fs::write(&legacy, plain.artifact.to_bytes())?;
        assert_eq!(run(&FullRunner, &legacy).exit_code, 3);
    }
    Ok(())
}

// Exercise the version store with complete compiler descriptors and inert
// runner bytes. An arbitrary byte string can no longer stand in for a binary.
mod bin_dir {
    use super::*;
    use harw_agent_artifact::ArtifactDigest;
    use harw_agent_compiler::bin_dir::{BUILD_RECORD_FILE, CURRENT_MARKER, InstalledVersion};
    use harw_agent_compiler::{BuildOptions, build};

    fn install(
        env: &CompilerEnv,
        version: &str,
        runner: &[u8],
        artifact_only: bool,
    ) -> Result<InstalledVersion, Box<dyn std::error::Error>> {
        let dir = env.home.join("agents/ec");
        std::fs::create_dir_all(&dir)?;
        let text = worker("ec", "[spawn]\nmax_depth = 0\n").replace("1.0.0", version);
        std::fs::write(dir.join("definition.toml"), text)?;
        let compiled = compile(env, "ec")?;
        let path = env.cwd.join("runner");
        std::fs::write(&path, runner)?;
        let options = BuildOptions {
            runner: Some(path),
            artifact_only,
            ..BuildOptions::default()
        };
        Ok(build(env, &compiled, &options, &FullRunner, &mut |_| {})?.installed)
    }

    #[test]
    fn test_install_links_the_current_version() -> TestResult {
        let (_root, env) = home_with(&[])?;
        let bin = BinDir::new(env.bin_dir());
        let first = install(&env, "1.0.0", b"one", false)?;
        let original = std::fs::read(&first.file)?;
        assert_eq!(std::fs::read(bin.link("ec"))?, original);
        let second = install(&env, "1.0.1", b"two", false)?;
        assert_eq!(std::fs::read(bin.link("ec"))?, std::fs::read(&second.file)?);
        let versions = bin.versions("ec")?;
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].dir_name, first.dir_name);
        assert_eq!(versions[1].dir_name, second.dir_name);
        assert!(versions[1].current && !versions[0].current);
        assert_eq!(bin.names(), ["ec"]);
        assert!(bin.use_version("ec", &first.dir_name).is_err());
        assert!(bin.set_current("ec", &first.dir_name).is_err());
        assert!(install(&env, "1.0.0", b"one", false).is_err());
        let output = env.cwd.join("existing");
        std::fs::write(&output, "unchanged")?;
        let options = BuildOptions {
            runner: Some(env.cwd.join("runner")),
            output: Some(output.clone()),
            ..BuildOptions::default()
        };
        assert!(build(&env, &compile(&env, "ec")?, &options, &FullRunner, &mut |_| {}).is_err());
        let other = worker("ec", "[spawn]\nmax_depth = 0\n")
            .replace("acme.agent.ec", "other.agent.ec")
            .replace("1.0.0", "1.0.2");
        std::fs::write(env.home.join("agents/ec/definition.toml"), other)?;
        let other = compile(&env, "ec")?;
        assert!(build(&env, &other, &options, &FullRunner, &mut |_| {}).is_err());
        assert_eq!(std::fs::read(output)?, b"unchanged");
        assert_eq!(bin.current("ec"), Some(second));
        assert_eq!(std::fs::read(first.file)?, original);
        Ok(())
    }

    #[test]
    fn test_use_switches_by_version_digest_or_dir_name() -> TestResult {
        let (_root, env) = home_with(&[])?;
        let bin = BinDir::new(env.bin_dir());
        let first = install(&env, "1.0.0", b"one", false)?;
        assert_eq!(bin.use_version("ec", "1.0.0")?, first);
        assert_eq!(bin.use_version("ec", &first.record.artifact_digest[..8])?, first);
        let second = install(&env, "1.0.0", b"two", false)?;
        assert_eq!(first.record.artifact_digest, second.record.artifact_digest);
        assert_ne!(first.record.local, second.record.local);
        assert_ne!(first.dir, second.dir);
        assert!(bin.use_version("ec", "1.0.0").is_err());
        assert!(bin.use_version("ec", "9.9.9").is_err());
        assert_eq!(bin.use_version("ec", &first.dir_name)?, first);
        assert_eq!(std::fs::read(bin.link("ec"))?, std::fs::read(&first.file)?);
        // Both binaries have valid footers and the same embedded artifact.
        std::fs::copy(&first.file, &second.file)?;
        assert!(bin.set_current("ec", &second.dir_name).is_err());
        assert_eq!(bin.current("ec"), Some(first));
        Ok(())
    }

    #[test]
    fn test_prune_keeps_current_and_the_newest_n() -> TestResult {
        let (_root, env) = home_with(&[])?;
        let bin = BinDir::new(env.bin_dir());
        let mut all = Vec::new();
        for byte in b"abcde" {
            all.push(install(&env, "1.0.0", &[*byte], false)?);
        }
        bin.use_version("ec", &all[0].dir_name)?;
        let dry = bin.prune_versions("ec", 1, true)?;
        assert_eq!(dry.len(), 3);
        assert_eq!(bin.versions("ec")?.len(), 5);
        let removed = bin.prune_versions("ec", 1, false)?;
        assert_eq!(removed, dry);
        assert_eq!(removed[0].dir_name, all[3].dir_name);
        assert_eq!(removed[1].dir_name, all[2].dir_name);
        assert_eq!(removed[2].dir_name, all[1].dir_name);
        assert_eq!(bin.versions("ec")?[1].dir_name, all[4].dir_name);
        assert_eq!(bin.prune_versions("ec", 0, false)?.len(), 1);
        assert_eq!(bin.versions("ec")?, [all[0].clone()]);
        Ok(())
    }

    #[test]
    fn artifact_only_never_replaces_the_active_record() -> TestResult {
        let (_root, env) = home_with(&[])?;
        let bin = BinDir::new(env.bin_dir());
        let active = install(&env, "1.0.0", b"runner", false)?;
        let receipt = active.dir.join(BUILD_RECORD_FILE);
        let json = std::fs::read(&receipt)?;
        let binary = std::fs::read(bin.link("ec"))?;
        let stage = install(&env, "1.0.0", b"runner", true)?;
        assert_eq!(stage.record.artifact_digest, active.record.artifact_digest);
        assert!(!stage.current);
        assert_ne!(stage.dir, active.dir);
        assert_eq!(std::fs::read(&receipt)?, json);
        assert_eq!(std::fs::read(bin.link("ec"))?, binary);
        assert_eq!(bin.current("ec"), Some(active.clone()));
        assert_eq!(bin.use_version("ec", "1.0.0")?, active);
        assert!(bin.use_version("ec", &stage.dir_name).is_err());
        assert!(bin.set_current("ec", &stage.dir_name).is_err());
        let raw: serde_json::Value = serde_json::from_slice(&json)?;
        assert_eq!(raw["local"]["file_blake3"], ArtifactDigest::of(&binary).to_hex());
        for field in ["source_revision", "runtime_proof", "remote_identity"] {
            assert_eq!(raw["local"].get(field), Some(&serde_json::Value::Null));
        }
        let compiled = compile(&env, "ec")?;
        for output in [bin.link("ec"), active.file.clone(), receipt] {
            let options = BuildOptions {
                artifact_only: true,
                output: Some(output),
                ..BuildOptions::default()
            };
            assert!(build(&env, &compiled, &options, &FullRunner, &mut |_| {}).is_err());
        }
        assert_eq!(bin.current("ec"), Some(active));
        assert_eq!(bin.prune_versions("ec", 0, false)?[0].dir_name, stage.dir_name);
        Ok(())
    }

    // Materialize the exact on-disk interruption states, without killing a
    // process or introducing a production fault flag. Replay must work even
    // if the installer's temporary directory is gone.
    fn image(v: &InstalledVersion, symlink: bool) -> std::io::Result<serde_json::Value> {
        let receipt = std::fs::read(v.dir.join(BUILD_RECORD_FILE))?;
        let file = std::fs::read(&v.file)?;
        Ok(serde_json::json!({
            "dir": v.dir_name,
            "receipt": ArtifactDigest::of(&receipt).to_hex(),
            "file": ArtifactDigest::of(&file).to_hex(),
            "symlink": symlink,
        }))
    }

    fn journal(
        bin: &BinDir,
        old: Option<&InstalledVersion>,
        new: &InstalledVersion,
        symlink: bool,
    ) -> std::io::Result<PathBuf> {
        let path = bin.versions_dir("ec").join(".switch-v1.json");
        let intent = serde_json::json!({
            "schema": "harwness.agent-switch/v1",
            "name": "ec",
            "before": old.map(|v| image(v, symlink)).transpose()?,
            "after": image(new, symlink)?,
        });
        std::fs::write(&path, intent.to_string())?;
        Ok(path)
    }

    fn as_copy(bin: &BinDir, v: &InstalledVersion) -> TestResult {
        let link = bin.link("ec");
        std::fs::remove_file(&link)?;
        harw_agent_artifact::write_executable(&link, &std::fs::read(&v.file)?)?;
        Ok(())
    }

    #[test]
    fn interrupted_copy_switch_reconciles_only_the_observed_side() -> TestResult {
        for (switched, mirrored) in [(false, false), (true, false), (true, true)] {
            let (_root, env) = home_with(&[])?;
            let bin = BinDir::new(env.bin_dir());
            let old = install(&env, "1.0.0", b"old", false)?;
            let new = install(&env, "1.0.0", b"new", false)?;
            let expected = if switched { &new } else { &old };
            as_copy(&bin, expected)?;
            let marker = bin.versions_dir("ec").join(CURRENT_MARKER);
            let witness = if mirrored { &new } else { &old };
            std::fs::write(&marker, &witness.dir_name)?;
            let pending = journal(&bin, Some(&old), &new, false)?;
            let prior_bytes = std::fs::read(&old.file)?;
            assert_eq!(bin.current("ec").as_ref(), Some(expected));
            assert_eq!(std::fs::read_to_string(&marker)?, witness.dir_name);
            assert!(pending.is_file(), "readers must not retire the journal");
            for _ in 0..2 {
                assert!(bin.prune_versions("ec", 2, false)?.is_empty());
                assert!(!pending.exists());
                assert_eq!(std::fs::read_to_string(&marker)?.trim(), expected.dir_name);
                assert_eq!(bin.current("ec").as_ref(), Some(expected));
                assert_eq!(std::fs::read(bin.link("ec"))?, std::fs::read(&expected.file)?);
                assert_eq!(std::fs::read(&old.file)?, prior_bytes);
            }
        }
        Ok(())
    }

    #[test]
    fn first_install_replay_never_activates_a_prepared_file() -> TestResult {
        for switched in [false, true] {
            let (_root, env) = home_with(&[])?;
            let bin = BinDir::new(env.bin_dir());
            let new = install(&env, "1.0.0", b"new", false)?;
            let marker = bin.versions_dir("ec").join(CURRENT_MARKER);
            std::fs::remove_file(&marker)?;
            if switched {
                as_copy(&bin, &new)?;
            } else {
                std::fs::remove_file(bin.link("ec"))?;
            }
            let pending = journal(&bin, None, &new, false)?;
            assert_eq!(bin.current("ec").as_ref(), switched.then_some(&new));
            assert!(bin.prune_versions("ec", 1, false)?.is_empty());
            assert_eq!(marker.exists(), switched);
            assert_eq!(bin.link("ec").exists(), switched);
            assert_eq!(bin.current("ec").as_ref(), switched.then_some(&new));
            assert!(!pending.exists());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlink_commit_is_visible_before_marker_repair() -> TestResult {
        let (_root, env) = home_with(&[])?;
        let bin = BinDir::new(env.bin_dir());
        let old = install(&env, "1.0.0", b"old", false)?;
        let new = install(&env, "1.0.1", b"new", false)?;
        let link = bin.link("ec");
        let target = new.file.strip_prefix(bin.root())?;
        std::fs::remove_file(&link)?;
        std::os::unix::fs::symlink(target, &link)?;
        let marker = bin.versions_dir("ec").join(CURRENT_MARKER);
        std::fs::write(&marker, &old.dir_name)?;
        let pending = journal(&bin, Some(&old), &new, true)?;
        assert_eq!(bin.current("ec").as_ref(), Some(&new));
        assert!(bin.set_current("ec", &old.dir_name).is_err(), "downgrade");
        assert!(!pending.exists());
        assert_eq!(std::fs::read_to_string(marker)?.trim(), new.dir_name);
        assert_eq!(std::fs::read_link(link)?, target);
        assert_eq!(bin.current("ec"), Some(new));
        Ok(())
    }

    #[test]
    fn replay_cannot_guess_between_identical_copies() -> TestResult {
        let (_root, env) = home_with(&[])?;
        let bin = BinDir::new(env.bin_dir());
        let old = install(&env, "1.0.0", b"runner", false)?;
        let mut other = old.record.clone();
        other.source_snapshot = "ab".repeat(32);
        let new = bin.install(&other, &std::fs::read(&old.file)?, true, false)?;
        assert_ne!(new.dir_name, old.dir_name);
        as_copy(&bin, &old)?;
        let pending = journal(&bin, Some(&old), &new, false)?;
        assert!(bin.current("ec").is_none());
        assert!(bin.set_current("ec", &new.dir_name).is_err());
        assert!(pending.is_file());
        let marker = bin.versions_dir("ec").join(CURRENT_MARKER);
        assert_eq!(std::fs::read_to_string(marker)?.trim(), old.dir_name);
        Ok(())
    }

    #[test]
    fn replay_rejects_unexplained_state_and_preserves_evidence() -> TestResult {
        for fault in ["copy", "marker", "receipt", "journal", "downgrade", "artifact"] {
            let (_root, env) = home_with(&[])?;
            let bin = BinDir::new(env.bin_dir());
            let old = install(&env, "1.0.0", b"old", false)?;
            let new = install(&env, "1.0.1", b"new", false)?;
            let marker = bin.versions_dir("ec").join(CURRENT_MARKER);
            as_copy(&bin, &new)?;
            std::fs::write(&marker, &old.dir_name)?;
            let pending = journal(&bin, Some(&old), &new, false)?;
            match fault {
                "copy" => std::fs::write(bin.link("ec"), b"third file")?,
                "marker" => {
                    as_copy(&bin, &old)?;
                    std::fs::write(&marker, &new.dir_name)?;
                }
                "receipt" => {
                    let mut changed = old.record.clone();
                    changed.sequence += 1;
                    std::fs::write(old.dir.join(BUILD_RECORD_FILE), serde_json::to_vec(&changed)?)?;
                }
                "journal" => std::fs::write(&pending, b"{")?,
                "downgrade" => {
                    std::fs::write(&marker, &new.dir_name)?;
                    journal(&bin, Some(&new), &old, false)?;
                }
                _ => {
                    std::fs::remove_file(&pending)?;
                    std::fs::write(&marker, &new.dir_name)?;
                    let staged = install(&env, "1.0.1", b"new", true)?;
                    journal(&bin, Some(&new), &staged, false)?;
                }
            }
            let evidence = std::fs::read(&pending)?;
            let selection = std::fs::read(&marker)?;
            let binary = std::fs::read(bin.link("ec"))?;
            assert!(bin.current("ec").is_none(), "{fault}");
            assert!(bin.prune_versions("ec", 0, false).is_err(), "{fault}");
            assert_eq!(std::fs::read(&pending)?, evidence);
            assert_eq!(std::fs::read(&marker)?, selection);
            assert_eq!(std::fs::read(bin.link("ec"))?, binary);
            assert!(old.file.is_file() && new.file.is_file());
        }
        Ok(())
    }

    #[test]
    fn legacy_current_is_checked_but_cannot_replace_a_bound_receipt() -> TestResult {
        let (_root, env) = home_with(&[])?;
        let bin = BinDir::new(env.bin_dir());
        let active = install(&env, "1.0.0", b"one", false)?;
        let mut record = active.record.clone();
        record.schema = "harwness.agent-build/v1".into();
        record.local = None;
        record.executable_digest = None;
        let id = BinDir::version_dir_name(&record.version, &record.artifact_digest);
        let root = bin.versions_dir("ec");
        let legacy = root.join(&id);
        std::fs::create_dir(&legacy)?;
        let bytes = harw_agent_artifact::append_to_executable(
            b"legacy runner",
            &compile(&env, "ec")?.artifact,
        );
        harw_agent_artifact::write_executable(&legacy.join("ec"), &bytes)?;
        std::fs::write(legacy.join(BUILD_RECORD_FILE), serde_json::to_vec(&record)?)?;
        // Simulate the original copy fallback, with no v2 evidence.
        std::fs::remove_file(bin.link("ec"))?;
        harw_agent_artifact::write_executable(&bin.link("ec"), &bytes)?;
        std::fs::write(root.join(CURRENT_MARKER), &id)?;
        let prior = bin.current("ec").ok_or("legacy copy")?;
        assert_eq!(prior.record, record);
        let pending = journal(&bin, Some(&prior), &active, false)?;
        assert!(bin.prune_versions("ec", 2, false)?.is_empty());
        assert!(!pending.exists());
        assert_eq!(bin.current("ec"), Some(prior));
        assert_eq!(bin.use_version("ec", "1.0.0")?, active);
        assert!(bin.set_current("ec", &id).is_err());
        assert_eq!(bin.current("ec"), Some(active));
        Ok(())
    }

    #[test]
    fn staged_first_and_interrupted_switch_fail_closed() -> TestResult {
        let (_root, env) = home_with(&[])?;
        let bin = BinDir::new(env.bin_dir());
        let stage = install(&env, "1.0.0", b"runner", true)?;
        assert!(bin.current("ec").is_none());
        assert!(!bin.link("ec").exists());
        let bytes = std::fs::read(&stage.file)?;
        assert!(bin.install(&stage.record, &bytes, false, true).is_err());
        let active = install(&env, "1.0.0", b"runner", false)?;
        let binary = std::fs::read(&active.file)?;
        let mut missing_pin = active.record.clone();
        missing_pin.executable_digest = None;
        assert!(bin.install(&missing_pin, &binary, true, true).is_err());
        let mut stale_pin = active.record.clone();
        stale_pin.executable_digest = Some(ArtifactDigest::of(b"wrong").to_hex());
        assert!(bin.install(&stale_pin, &binary, true, true).is_err());
        let mut forged = active.record.clone();
        forged.definition_id = "other.agent.ec@1".into();
        assert!(bin.install(&forged, &binary, true, true).is_err());
        let mut older = active.record.clone();
        older.harw_version = "0.0.1".into();
        assert!(bin.install(&older, &binary, true, true).is_err());
        assert_eq!(bin.current("ec"), Some(active.clone()));
        let marker = bin.versions_dir("ec").join(CURRENT_MARKER);
        std::fs::write(&marker, &stage.dir_name)?;
        assert!(bin.current("ec").is_none());
        assert!(bin.prune_versions("ec", 0, false).is_err());
        assert!(bin.set_current("ec", &active.dir_name).is_err());
        assert_eq!(std::fs::read(bin.link("ec"))?, binary);
        std::fs::write(marker, &active.dir_name)?;
        assert_eq!(bin.current("ec"), Some(active));
        Ok(())
    }
}
