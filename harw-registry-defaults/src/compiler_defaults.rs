//! The built-in defaults of the agent compiler
//! ([`harw_agent_compiler::builtins::BuiltinDefaults`]).
//!
//! # Responsibility
//! `harw-agent-compiler` (layer C) states what it reads from the composition
//! layer — the embedded role and base definitions, the context-program
//! library, the [capability catalog](crate::capability_catalog) and the
//! [roster](crate::roster)'s generic ceilings — as a trait, and this crate
//! implements it ([`RegistryCompilerDefaults`]). The dependency points from
//! here to the compiler, not back (§6, §35).
//!
//! # Use
//! Every program that compiles agents calls [`install`] once before the
//! first compile (the `harw` binary at start, tests before building a
//! compiler). Installing twice is harmless.
//!
//! # Concurrency
//! Static data, `Send + Sync`.

use std::collections::HashMap;

use harw_agent_compiler::builtins::{
    BuiltinDefaults, RoleDefaults, ToolCapability, install_builtin_defaults,
};
use harw_agent_dsl::AgentIr;
use harw_agent_dsl::bind::ContextProgramLibrary;
use harw_agent_dsl::classify::ToolClassifier;
use harw_agent_dsl::diagnostics::SourceFile;
use time::OffsetDateTime;

use crate::capability_catalog::{self, CapabilityCatalog, CapabilityClass, ToolPattern};
use crate::{embedded_agents, roster};

/// The compiler's built-in defaults from this crate's static data.
#[derive(Debug, Clone, Copy, Default)]
pub struct RegistryCompilerDefaults;

/// The one instance [`install`] registers.
pub static COMPILER_DEFAULTS: RegistryCompilerDefaults = RegistryCompilerDefaults;

/// Capability classes that write, run processes or act on the host.
const WRITING_CLASSES: &[&str] = &[
    CapabilityClass::Write.as_str(),
    CapabilityClass::WriteOther.as_str(),
    CapabilityClass::Shell.as_str(),
    CapabilityClass::Host.as_str(),
];

/// Installs [`COMPILER_DEFAULTS`] for this process (see the module docs).
pub fn install() {
    // `false` only means an installation already exists; every caller
    // installs this same data.
    let _installed_now = install_builtin_defaults(&COMPILER_DEFAULTS);
}

impl BuiltinDefaults for RegistryCompilerDefaults {
    fn capability(&self, tool: &str) -> Option<ToolCapability> {
        capability_catalog::lookup(tool).map(|entry| ToolCapability {
            provider_id: entry.provider.id,
            crate_name: entry.provider.crate_name,
            feature: entry.feature(),
            class: entry.class.as_str(),
            always_available: entry.always_available,
        })
    }

    fn missing_owner(&self, tool: &str) -> Option<&'static str> {
        capability_catalog::runtime_gap(tool).map(|gap| gap.missing)
    }

    fn catalog_labels(&self) -> Vec<String> {
        capability_catalog::CATALOG
            .iter()
            .map(|entry| entry.pattern.label())
            .collect()
    }

    fn catalog_tools(&self) -> Vec<&'static str> {
        capability_catalog::CATALOG
            .iter()
            .filter_map(|entry| match entry.pattern {
                ToolPattern::Exact(tool) => Some(tool),
                ToolPattern::Prefix(_) => None,
            })
            .collect()
    }

    fn core_feature(&self) -> &'static str {
        capability_catalog::CORE_FEATURE
    }

    fn spawn_tools(&self) -> &'static [&'static str] {
        capability_catalog::SPAWN_TOOLS
    }

    fn is_handoff_tool(&self, tool: &str) -> bool {
        capability_catalog::is_handoff_tool(tool)
    }

    fn writing_classes(&self) -> &'static [&'static str] {
        WRITING_CLASSES
    }

    fn tool_classifier(&self) -> &dyn ToolClassifier {
        &CapabilityCatalog
    }

    fn source_files(&self) -> Vec<SourceFile> {
        embedded_agents::builtin_source_files()
    }

    fn context_program_library(&self) -> Result<ContextProgramLibrary, String> {
        embedded_agents::builtin_context_program_library().map_err(|error| error.to_string())
    }

    fn agent_irs(&self, now: OffsetDateTime) -> Result<HashMap<String, AgentIr>, String> {
        embedded_agents::builtin_agent_irs(now).map_err(|error| error.to_string())
    }

    fn base_irs(&self, now: OffsetDateTime) -> Result<HashMap<String, AgentIr>, String> {
        embedded_agents::builtin_base_irs(now).map_err(|error| error.to_string())
    }

    fn assigned_ancestry(&self, name: &str) -> Option<&'static [&'static str]> {
        crate::profile::role_names::assigned_ancestry(name)
    }

    fn roles(&self) -> RoleDefaults {
        RoleDefaults {
            base_definition_names: embedded_agents::BASE_DEFINITION_NAMES,
            worker_base_name: embedded_agents::WORKER_BASE_NAME,
            child_orchestrator_base_name: embedded_agents::CHILD_ORCHESTRATOR_BASE_NAME,
            generic_worker_base: roster::GENERIC_WORKER_BASE,
            generic_worker_max_depth: roster::GENERIC_WORKER_MAX_DEPTH,
            generic_child_orchestrator_base: roster::GENERIC_CHILD_ORCHESTRATOR_BASE,
            generic_uia_worker_base: roster::GENERIC_UIA_WORKER_BASE,
            generic_worker_write_tools: roster::GENERIC_WORKER_WRITE_TOOLS,
            generic_root_orchestrator_base: roster::GENERIC_ROOT_ORCHESTRATOR_BASE,
            generic_orchestrator_pass_on_tools: roster::GENERIC_CHILD_ORCHESTRATOR_PASS_ON_TOOLS,
            test_engineer_definition_id: roster::TEST_ENGINEER_DEFINITION_ID,
            test_engineer_extra_tools: roster::TEST_ENGINEER_EXTRA_TOOLS,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use harw_agent_compiler::discovery::Target;
    use harw_agent_compiler::passes::{Pass, RightsCheck};
    use harw_agent_compiler::unit::RightsFlow;
    use harw_agent_compiler::{AgentInput, CompileError, Compiler, CompilerEnv, CompilerOptions};
    use harw_agent_dsl::Diagnostics;

    use super::*;
    use crate::config_agents::ConfigAgents;
    use crate::roster::{AgentRoster, RosterSkipReason, RosterWarning};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn a_missing_runtime_never_supplies_a_provider() {
        let defaults = RegistryCompilerDefaults;
        for tool in capability_catalog::UNBOUND_SURFACES {
            assert!(defaults.missing_owner(tool).is_some());
            assert!(defaults.capability(tool).is_none());
        }
        assert!(defaults.missing_owner("py30.exec").is_none());
        assert!(defaults.missing_owner("browser.open").is_none());
    }

    #[test]
    fn test_capability_mirrors_the_catalog_row() -> TestResult {
        let defaults = RegistryCompilerDefaults;
        let entry = capability_catalog::lookup("fs.read").ok_or("fs.read is catalogued")?;
        let capability = defaults.capability("fs.read").ok_or("fs.read capability")?;
        assert_eq!(capability.provider_id, entry.provider.id);
        assert_eq!(capability.crate_name, entry.provider.crate_name);
        assert_eq!(capability.feature, entry.feature());
        assert_eq!(capability.class, entry.class.as_str());
        assert_eq!(capability.always_available, entry.always_available);
        assert!(
            defaults.capability("transfer_to_explorer").is_some(),
            "prefix row"
        );
        assert!(defaults.capability("no.such.tool").is_none());
        Ok(())
    }

    #[test]
    fn test_catalog_views_cover_every_row() {
        let defaults = RegistryCompilerDefaults;
        assert_eq!(
            defaults.catalog_labels().len(),
            capability_catalog::CATALOG.len()
        );
        assert!(
            defaults
                .catalog_labels()
                .contains(&"transfer_to_*".to_owned())
        );
        let tools = defaults.catalog_tools();
        assert!(tools.contains(&"fs.read"));
        assert!(!tools.iter().any(|tool| tool.starts_with("transfer_to_")));
        assert_eq!(defaults.core_feature(), capability_catalog::CORE_FEATURE);
        assert!(defaults.is_handoff_tool("transfer_to_explorer"));
        assert!(!defaults.is_handoff_tool("fs.read"));
        assert_eq!(
            defaults.writing_classes(),
            ["write", "write-other", "shell", "host"]
        );
        assert_eq!(
            defaults.tool_classifier().classify("fs.write"),
            CapabilityCatalog.classify("fs.write")
        );
    }

    #[test]
    fn test_definitions_and_role_names_come_from_the_embedded_tree() -> TestResult {
        let defaults = RegistryCompilerDefaults;
        assert_eq!(
            defaults.source_files().len(),
            embedded_agents::builtin_source_files().len()
        );
        let roles = defaults.agent_irs(OffsetDateTime::UNIX_EPOCH)?;
        let names = defaults.roles();
        assert!(roles.contains_key(names.generic_worker_base));
        assert!(roles.contains_key(names.generic_uia_worker_base));
        assert!(roles.contains_key(names.generic_root_orchestrator_base));
        let pass_on = names.generic_orchestrator_pass_on_tools;
        assert_eq!(pass_on, roster::GENERIC_CHILD_ORCHESTRATOR_PASS_ON_TOOLS);
        assert!(pass_on.contains(&"shell.exec"));
        for tool in crate::profile::JOB_TOOLS {
            assert!(pass_on.contains(tool), "{tool}");
        }
        let bases = defaults.base_irs(OffsetDateTime::UNIX_EPOCH)?;
        assert!(bases.contains_key(names.worker_base_name));
        assert!(bases.contains_key(names.child_orchestrator_base_name));
        assert_eq!(
            names.base_definition_names,
            embedded_agents::BASE_DEFINITION_NAMES
        );
        defaults.context_program_library()?;
        Ok(())
    }

    fn compiler_in(home: &Path) -> TestResult<Compiler> {
        install();
        let env = CompilerEnv::isolated(home.to_path_buf(), home.to_path_buf());
        Ok(Compiler::new(env, CompilerOptions::default())?)
    }

    /// The rights check of the compiler over the definition `name`.
    fn checked(compiler: &mut Compiler, name: &str) -> TestResult<(Diagnostics, RightsFlow)> {
        let Target::Entry(entry) = compiler.resolve(&AgentInput::Name(name.to_owned()))? else {
            return Err(format!("{name} does not parse").into());
        };
        let mut unit = compiler.front_end(&entry)?;
        let diagnostics = RightsCheck {
            ceilings: compiler.ceilings(),
            author: None,
        }
        .run(&mut unit);
        Ok((diagnostics, unit.rights.ok_or("rights flow")?))
    }

    fn definition(name: &str, role: &str, extends: Option<&str>, body: &str) -> String {
        let extends = extends.map_or_else(String::new, |base| {
            format!("extends = {{ id = \"harwness.agent.{base}@1\" }}\n")
        });
        format!(
            "schema = \"harwness.agent/v1\"\nid = \"acme.agent.{name}@1\"\nversion = \"1.0.0\"\n{extends}role = \"{role}\"\nspecialization = \"{name}\"\n\n{body}\n"
        )
    }

    /// The compiler bounds a definition by the same base role as the roster
    /// and reports exactly the pass-on tools the roster would remove.
    #[test]
    fn test_the_compiler_and_the_roster_agree_on_ceilings_and_pass_on_tools() -> TestResult {
        /// Base role and removed pass-on tools; `None` without a ceiling.
        type Expected = Option<(&'static str, &'static [&'static str])>;

        struct Case {
            name: &'static str,
            role: &'static str,
            extends: Option<&'static str>,
            body: &'static str,
            expected: Expected,
        }

        fn root(name: &'static str, extends: &'static str, expected: Expected) -> Case {
            Case {
                name,
                role: "root-orchestrator",
                extends: Some(extends),
                body: "",
                expected,
            }
        }

        let cases = [
            Case {
                name: "lead-over-base",
                role: "child-orchestrator",
                extends: Some("child-orchestrator-base"),
                body: "[delegation]\npass_on_tools = [\"fs.write\", \"web.fetch\", \"job.status\", \"shell.exec\", \"job.start\", \"agents.commit_proposal\"]",
                expected: Some(("analysis-orchestrator", &["agents.commit_proposal"])),
            },
            // The same base role, but only the list of the real role counts.
            Case {
                name: "lead-over-analysis",
                role: "child-orchestrator",
                extends: Some("analysis-orchestrator"),
                body: "[delegation]\npass_on_tools = [\"fs.write\", \"cargo.test_one\", \"shell.exec\"]",
                expected: Some((
                    "analysis-orchestrator",
                    &["cargo.test_one", "fs.write", "shell.exec"],
                )),
            },
            Case {
                name: "own-root",
                role: "root-orchestrator",
                extends: None,
                body: "[delegation]\npass_on_tools = [\"fs.write\", \"agents.commit_proposal\"]",
                expected: Some(("root-orchestrator", &["agents.commit_proposal"])),
            },
            root(
                "root-over-base",
                "child-orchestrator-base",
                Some(("root-orchestrator", &[])),
            ),
            root(
                "root-over-coding",
                "coding-orchestrator",
                Some(("root-orchestrator", &[])),
            ),
            root("root-over-explorer", "explorer", None),
            // It holds `fs.write` but cannot pass it on.
            Case {
                name: "writer",
                role: "worker",
                extends: Some("worker-base"),
                body: "[tools]\nadmitted = [\"fs.read\", \"fs.write\"]\n\n[delegation]\npass_on_tools = [\"fs.read\", \"fs.write\"]",
                expected: Some(("analyst", &["fs.write"])),
            },
        ];
        let home = tempfile::tempdir()?;
        for case in &cases {
            let dir = home.path().join("agents").join(case.name);
            std::fs::create_dir_all(&dir)?;
            std::fs::write(
                dir.join("definition.toml"),
                definition(case.name, case.role, case.extends, case.body),
            )?;
        }
        let config = harw_config::discover_config(&[home.path().to_path_buf()])?;
        let started = AgentRoster::from_irs(
            &embedded_agents::builtin_agent_irs(OffsetDateTime::UNIX_EPOCH)?,
            &ConfigAgents::from_config(&config)?,
        )?;
        let mut compiler = compiler_in(home.path())?;
        for case in &cases {
            let name = case.name;
            let mut skipped = false;
            let mut removed: Vec<&str> = Vec::new();
            for warning in started.warnings() {
                match warning {
                    RosterWarning::Skipped {
                        agent,
                        reason: RosterSkipReason::NoMatchingBaseRole,
                        ..
                    } if agent == name => skipped = true,
                    RosterWarning::PassOnToolsRemoved { agent, tools } if agent == name => {
                        removed.extend(tools.iter().map(String::as_str));
                    }
                    _ => {}
                }
            }
            removed.sort_unstable();
            let (_, flow) = checked(&mut compiler, name)?;
            let Some((base_role, over)) = case.expected else {
                assert!(skipped, "{name}: roster");
                assert!(flow.base.is_none(), "{name}: compiler");
                continue;
            };
            assert!(!skipped, "{name}");
            let entry = started.entry(name).ok_or(name)?;
            assert_eq!(entry.base_role, base_role, "{name}: roster");
            assert_eq!(removed, over, "{name}: roster");
            let base = flow.base.ok_or(name)?;
            assert_eq!(base.base_role, base_role, "{name}: compiler");
            assert_eq!(flow.over_base.added_pass_on_tools, over, "{name}: compiler");
        }
        Ok(())
    }

    #[test]
    fn test_the_bundled_orchestrators_stay_within_their_base_role() -> TestResult {
        let home = tempfile::tempdir()?;
        let mut compiler = compiler_in(home.path())?;
        for name in [
            "debug-orchestrator",
            "dependency-research-orchestrator",
            "implementation-orchestrator",
            "security-inspection-orchestrator",
            "intel-analysis-orchestrator",
            "wargaming-orchestrator",
            "evidence-review-orchestrator",
        ] {
            let (diagnostics, _) = checked(&mut compiler, name)?;
            assert!(!diagnostics.has_errors(), "{name}: {diagnostics}");
        }
        for name in [
            "debug-orchestrator",
            "dependency-research-orchestrator",
            "implementation-orchestrator",
            "security-inspection-orchestrator",
            "intel-analysis-orchestrator",
            "wargaming-orchestrator",
        ] {
            compiler
                .compile_input(&AgentInput::Name(name.to_owned()))
                .map_err(|error| format!("{name}: {error}"))?;
        }
        Ok(())
    }

    /// The `cargo.test_one` exception of the roster: one definition ID only.
    #[test]
    fn test_only_the_bundled_test_engineer_may_hold_cargo_test_one() -> TestResult {
        let home = tempfile::tempdir()?;
        let dir = home.path().join("agents").join("tester");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("definition.toml"),
            definition(
                "tester",
                "worker",
                Some("worker-base"),
                "[tools]\nadmitted = [\"fs.read\", \"fs.write\", \"cargo.test_one\"]",
            ),
        )?;
        let mut compiler = compiler_in(home.path())?;

        let (diagnostics, flow) = checked(&mut compiler, "test-engineer")?;
        assert!(!diagnostics.has_errors(), "{diagnostics}");
        let base = flow.base.ok_or("no ceiling")?;
        assert_eq!(base.base_role, "analyst");
        assert!(base.hold_only_tools.contains("cargo.test_one"));

        let (_, flow) = checked(&mut compiler, "tester")?;
        assert_eq!(flow.over_base.added_tools, ["cargo.test_one"]);
        Ok(())
    }

    #[test]
    fn assigned_read_compiles_only_below_its_exact_builtin_parent_chain() -> TestResult {
        use crate::profile::role_names::{
            ASSIGNED_READ_SUPERVISOR as LEAD, ASSIGNED_READER as READER, ROOT_ORCHESTRATOR as ROOT,
        };
        let home = tempfile::tempdir()?;
        let mut compiler = compiler_in(home.path())?;
        for name in [LEAD, READER] {
            let Err(error) = compiler.compile_input(&AgentInput::Name(name.into())) else {
                return Err(format!("standalone {name} unexpectedly compiled").into());
            };
            assert!(error.to_string().contains("exact built-in parent chain"));
        }
        let compiled = compiler.compile_input(&AgentInput::Name(ROOT.into()))?;
        for (parent, name, depth) in [(ROOT, LEAD, 1), (LEAD, READER, 2)] {
            let links: Vec<_> = compiled.unit.children.iter().filter(|edge| edge.name == name).collect();
            assert!(matches!(links.as_slice(), [edge] if edge.parent == parent
                && edge.id == format!("harwness.agent.{name}@1")
                && edge.depth == depth && edge.read_only && !edge.snapshot.is_empty()));
        }
        Ok(())
    }

    #[test]
    fn assigned_reader_rejects_config_layer_name_shadow() -> TestResult {
        let home = tempfile::tempdir()?;
        let dir = home.path().join("agents/assigned-reader");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("definition.toml"), definition(
            "assigned-reader", "worker", Some("worker-base"), "[tools]\nadmitted = ['fs.read']",
        ))?;
        let mut compiler = compiler_in(home.path())?;
        let Err(error) = compiler.compile_input(&AgentInput::Name("root-orchestrator".into())) else {
            return Err("a local alias is not a trusted reader".into());
        };
        assert!(error.to_string().contains("exact built-in parent chain"), "{error}");
        Ok(())
    }

    #[test]
    fn test_the_depth_bound_covers_the_whole_embedded_family() -> TestResult {
        let home = tempfile::tempdir()?;
        let top = |name: &str, depth: u32| {
            definition(
                name,
                "root-orchestrator",
                None,
                &format!("[delegation]\ntargets = [\"mid\"]\n\n[spawn]\nmax_depth = {depth}"),
            )
        };
        for (name, text) in [
            ("top", top("top", 1)),
            ("top2", top("top2", 2)),
            (
                "mid",
                definition(
                    "mid",
                    "child-orchestrator",
                    Some("child-orchestrator-base"),
                    "[delegation]\ntargets = [\"leaf\"]",
                ),
            ),
            (
                "leaf",
                definition(
                    "leaf",
                    "worker",
                    Some("worker-base"),
                    "[tools]\nadmitted = [\"fs.read\"]\n\n[spawn]\nmax_depth = 0",
                ),
            ),
        ] {
            let dir = home.path().join("agents").join(name);
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join("definition.toml"), text)?;
        }
        let mut compiler = compiler_in(home.path())?;

        match compiler.compile_input(&AgentInput::Name("top".to_owned())) {
            Err(CompileError::Diagnostics(diagnostics)) => {
                assert!(
                    diagnostics.codes().contains(&"HARW-BUILD-013"),
                    "{diagnostics}"
                );
                assert!(
                    diagnostics.to_string().contains("2 levels"),
                    "{diagnostics}"
                );
            }
            Err(other) => return Err(format!("top: {other}").into()),
            Ok(_) => return Err("top must not build with max_depth 1".into()),
        }
        compiler
            .compile_input(&AgentInput::Name("top2".to_owned()))
            .map_err(|error| format!("top2: {error}"))?;
        Ok(())
    }
}
