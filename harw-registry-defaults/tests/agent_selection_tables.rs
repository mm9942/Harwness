//! Tabellen über die eingebauten und mitgelieferten Agentendefinitionen:
//! welcher Orchestrator welche Worker nennt, was er ihnen weitergeben darf und
//! woran die Auswahl sie erkennt (`[selection]`, `[delegation]`).
//!
//! # Grundlage
//! Der Roster entsteht wie zur Laufzeit: eingebaute Rollen plus das von
//! `harw_home::ensure_home` frisch angelegte Bundle. Die Tabellen beschreiben
//! den Sollzustand; eine Abweichung ist ein Fehler der Definition, nicht der
//! Tabelle.
//!
//! # Ausführung
//! Entscheidung vom 22.12.2026: Orchestratoren lassen Befehle durch ihre Worker
//! ausführen und führen sie nie selbst aus. [`EXECUTION_TOOLS`] nennt deshalb
//! nur, wer ein Ziel hat, das sie braucht, und der Root, der alles unter sich
//! begrenzt; admittiert ist keines davon bei einem Orchestrator.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::{TestError, TestResult, ctx};
use harw_agent_dsl::parse::parse_toml;
use harw_agent_dsl::raw::RawAgentDefinition;
use harw_agent_dsl::roles::AgentRoleId;
use harw_registry_defaults::capability_catalog::WORK_DRIVER_TOOLS;
use harw_registry_defaults::config_agents::{AgentOrigin, ConfigAgents};
use harw_registry_defaults::embedded_agents::{builtin_agent_irs, builtin_agent_toml};
use harw_registry_defaults::profile::{DOD_READ_TOOLS, role_names};
use harw_registry_defaults::roster::{
    AgentRoster, GENERIC_CHILD_ORCHESTRATOR_PASS_ON_TOOLS, RosterEntry, RosterWarning,
};
use time::OffsetDateTime;

/// Ausführende Werkzeuge, die ein Orchestrator nur weitergeben, nie selbst
/// aufrufen darf. `job.status/logs/stop/list` fehlen: die admittieren die
/// Orchestratoren selbst, um Jobs ihrer Worker zu verfolgen.
const EXECUTION_TOOLS: &[&str] = &[
    "shell.exec",
    "job.start",
    "job.suspend",
    "job.resume",
    "cargo.test_one",
];

/// Eingebaute Rollen plus unverändertes Bundle.
fn roster() -> TestResult<AgentRoster> {
    let home = tempfile::tempdir().map_err(ctx("tempdir"))?;
    let report = harw_home::ensure_home(home.path()).map_err(ctx("Bundle anlegen"))?;
    let config =
        harw_config::discover_config(&[home.path().to_path_buf(), report.profile_dir.clone()])
            .map_err(ctx("Discovery"))?;
    let agents = ConfigAgents::from_config(&config).map_err(ctx("Agenten senken"))?;
    let builtin =
        builtin_agent_irs(OffsetDateTime::now_utc()).map_err(ctx("eingebaute Rollen senken"))?;
    AgentRoster::from_irs(&builtin, &agents).map_err(ctx("Roster"))
}

fn entry<'a>(roster: &'a AgentRoster, name: &str) -> TestResult<&'a RosterEntry> {
    roster
        .entry(name)
        .ok_or_else(|| TestError::Unexpected(format!("{name} fehlt im Roster")))
}

fn is_orchestrator(role: AgentRoleId) -> bool {
    matches!(
        role,
        AgentRoleId::RootOrchestrator | AgentRoleId::ChildOrchestrator
    )
}

fn orchestrators(roster: &AgentRoster) -> Vec<&RosterEntry> {
    roster
        .entries()
        .filter(|entry| is_orchestrator(entry.role))
        .collect()
}

/// Die Rohform jeder eingebauten und mitgelieferten Definition nach
/// `specialization`, ohne die Basis-Layer.
fn raw_definitions() -> TestResult<BTreeMap<String, RawAgentDefinition>> {
    let bundled = harw_home::bundled_files()
        .iter()
        .filter(|file| {
            file.relative_path.starts_with("agents/")
                && file.relative_path.ends_with("/definition.toml")
        })
        .map(|file| file.contents);
    let mut raws = BTreeMap::new();
    for source in builtin_agent_toml()
        .iter()
        .map(|(_, source)| *source)
        .chain(bundled)
    {
        let raw = parse_toml(source).map_err(ctx("Definition parsen"))?;
        raws.insert(raw.specialization.clone(), raw);
    }
    Ok(raws)
}

/// `[delegation].pass_on_tools`, wie die Datei es nennt; `None` ohne Angabe.
fn stated_pass_on(raw: &RawAgentDefinition) -> Option<Vec<&str>> {
    let tools = raw
        .tables
        .get("delegation")?
        .get("pass_on_tools")?
        .as_array()?;
    Some(tools.iter().filter_map(|tool| tool.as_str()).collect())
}

fn passes_on(entry: &RosterEntry, tool: &str) -> bool {
    entry
        .ir
        .spawn
        .pass_on_tools
        .iter()
        .any(|passed| passed == tool)
}

/// Die Namen einer lesenden Werkzeugfamilie (`fsread.` bzw. `git.`).
fn family(prefix: &str) -> Vec<&'static str> {
    GENERIC_CHILD_ORCHESTRATOR_PASS_ON_TOOLS
        .iter()
        .copied()
        .filter(|tool| tool.starts_with(prefix))
        .collect()
}

#[test]
fn the_bundle_is_complete_and_counts_as_bundled() -> TestResult {
    let roster = roster()?;
    let bundled = roster
        .entries()
        .filter(|entry| entry.origin == AgentOrigin::Bundled)
        .count();
    let files = harw_home::bundled_files()
        .iter()
        .filter(|file| file.relative_path.ends_with("/definition.toml"))
        .count();
    assert_eq!(bundled, files);
    assert_eq!(roster.len(), role_names::ALL.len() + files);
    Ok(())
}

/// Jedes Ziel ist startbar: seine Pflichtwerkzeuge hat der Orchestrator
/// selbst oder darf sie weitergeben.
#[test]
fn every_declared_target_gets_its_required_tools() -> TestResult {
    let roster = roster()?;
    for orchestrator in orchestrators(&roster) {
        for name in orchestrator.ir.spawn.delegation_targets.iter().flatten() {
            // Eingebaute Definitionen dürfen Bundle-Agenten nennen; hier sind
            // alle geladen.
            let target = entry(&roster, name)?;
            for tool in &target.required_tools {
                assert!(
                    orchestrator.tools.contains(tool) || passes_on(orchestrator, tool),
                    "{} kann {name} nicht starten: {tool} fehlt",
                    orchestrator.name
                );
            }
        }
    }
    Ok(())
}

#[test]
fn every_orchestrator_states_what_it_passes_on() -> TestResult {
    let roster = roster()?;
    let raws = raw_definitions()?;
    for orchestrator in orchestrators(&roster) {
        let name = &orchestrator.name;
        let raw = raws
            .get(name)
            .ok_or_else(|| TestError::Unexpected(format!("{name}: Rohform fehlt")))?;
        let stated = stated_pass_on(raw)
            .ok_or_else(|| TestError::Unexpected(format!("{name}: pass_on_tools fehlt")))?;
        // Die Klemme nimmt keiner mitgelieferten Definition etwas weg.
        assert_eq!(orchestrator.ir.spawn.pass_on_tools, stated, "{name}");
        for tool in &stated {
            assert!(
                !tool.ends_with(".commit_proposal") && !tool.ends_with(".reject_proposal"),
                "{name} gibt {tool} weiter"
            );
        }
    }
    assert!(
        !roster.warnings().iter().any(|warning| matches!(
            warning,
            RosterWarning::PassOnToolsRemoved { .. }
                | RosterWarning::ChildOrchestratorsRemoved { .. }
                | RosterWarning::Skipped { .. }
        )),
        "{:?}",
        roster.warnings()
    );
    Ok(())
}

/// Wer Ausführung weitergibt, steht hier vollständig; jeder andere
/// Orchestrator reicht keines der Werkzeuge weiter, und keiner führt selbst
/// aus.
#[test]
fn execution_is_passed_on_where_a_worker_needs_it_and_never_held() -> TestResult {
    let roster = roster()?;
    let table: [(&str, &[&str]); 4] = [
        (role_names::ROOT_ORCHESTRATOR, EXECUTION_TOOLS),
        (role_names::CODING_ORCHESTRATOR, EXECUTION_TOOLS),
        ("implementation-orchestrator", EXECUTION_TOOLS),
        ("debug-orchestrator", &["cargo.test_one"]),
    ];
    for (name, _) in table {
        entry(&roster, name)?;
    }
    for orchestrator in orchestrators(&roster) {
        let name = orchestrator.name.as_str();
        let expected: &[&str] = table
            .iter()
            .find(|(listed, _)| *listed == name)
            .map(|(_, tools)| *tools)
            .unwrap_or_default();
        let passed: Vec<&str> = EXECUTION_TOOLS
            .iter()
            .copied()
            .filter(|tool| passes_on(orchestrator, tool))
            .collect();
        assert_eq!(passed, expected, "{name}");
        for tool in EXECUTION_TOOLS {
            assert!(
                !orchestrator.tools.iter().any(|admitted| admitted == tool),
                "{name} darf {tool} nicht selbst aufrufen"
            );
        }
        assert!(!orchestrator.ir.permissions.shell, "{name}: shell");
    }
    Ok(())
}

#[test]
fn builtin_orchestrators_name_exactly_their_workers() -> TestResult {
    let roster = roster()?;
    let table: [(&str, &[&str]); 6] = [
        (role_names::ASSIGNED_READ_SUPERVISOR, &[role_names::ASSIGNED_READER]),
        (
            role_names::ROOT_ORCHESTRATOR,
            &[
                "coding-orchestrator",
                "research-orchestrator",
                "analysis-orchestrator",
                "assigned-read-supervisor",
                "explorer",
                "researcher",
                "researcher-deps",
                "dependency-researcher",
                "researcher-web",
                "planner",
                "analyst",
                "executor",
                "memory-steward",
                "intel-scout",
                "context-steward",
            ],
        ),
        (
            role_names::MATRIX_GAME_MASTER,
            &[
                "intel-web-researcher",
                "evidence-collector",
                "evidence-critic",
                "matrix-player",
                "matrix-umpire",
                "matrix-market",
                "matrix-redcell",
            ],
        ),
        (
            role_names::CODING_ORCHESTRATOR,
            &[
                "planner",
                "explorer",
                "executor",
                "researcher-deps",
                "dependency-researcher",
            ],
        ),
        (
            role_names::RESEARCH_ORCHESTRATOR,
            &[
                "explorer",
                "researcher",
                "researcher-deps",
                "dependency-researcher",
                "researcher-web",
                "analyst",
            ],
        ),
        (
            role_names::ANALYSIS_ORCHESTRATOR,
            &[
                "analyst",
                "explorer",
                "researcher-deps",
                "planner",
                "security-egress-triage",
                "security-baseline-triage",
                "security-structure-triage",
                "security-endpoint-triage",
            ],
        ),
    ];
    for (name, expected) in table {
        let targets = roster
            .delegation_targets(name)
            .ok_or_else(|| TestError::Unexpected(format!("{name}: keine Ziele")))?;
        let declared: BTreeSet<&str> = targets.iter().map(String::as_str).collect();
        let expected: BTreeSet<&str> = expected.iter().copied().collect();
        assert_eq!(declared, expected, "{name}");
        assert_eq!(targets.len(), expected.len(), "{name}: doppelte Ziele");
    }
    // Die Sitze startet nur der Runner, nie das Modell per Übergabe.
    let master = entry(&roster, role_names::MATRIX_GAME_MASTER)?;
    for seat in [
        role_names::MATRIX_PLAYER,
        role_names::MATRIX_UMPIRE,
        role_names::MATRIX_MARKET,
        role_names::MATRIX_REDCELL,
    ] {
        let transfer = format!("transfer_to_{seat}");
        assert!(
            master.ir.tools.forbidden.contains(&transfer),
            "{transfer} muss verboten bleiben"
        );
    }
    Ok(())
}

#[test]
fn builtin_orchestrators_pass_on_their_tool_families() -> TestResult {
    let roster = roster()?;
    let write = ["fs.write", "fs.edit"];
    let web = ["web.search", "web.fetch"];
    let registries = ["web.docs_rs", "web.crates_io"];
    let read = [family("fsread."), family("git.")].concat();
    assert!(!read.is_empty());
    let expect = |name: &str, included: &[&[&str]], excluded: &[&[&str]]| -> TestResult {
        let orchestrator = entry(&roster, name)?;
        for tool in included.concat() {
            assert!(passes_on(orchestrator, tool), "{name}: {tool} fehlt");
        }
        for tool in excluded.concat() {
            assert!(
                !passes_on(orchestrator, tool),
                "{name}: {tool} gehört nicht dazu"
            );
        }
        Ok(())
    };
    expect(
        role_names::ROOT_ORCHESTRATOR,
        &[
            &write,
            &web,
            &registries,
            &read,
            DOD_READ_TOOLS,
            WORK_DRIVER_TOOLS,
            EXECUTION_TOOLS,
            &[
                "agents.validate",
                "agents.list_proposals",
                "agents.write_definition",
                "agents.write_uia",
                "skills.validate",
                "skills.list_proposals",
                "skills.propose",
            ],
        ],
        &[&[
            "agents.commit_proposal",
            "agents.reject_proposal",
            "skills.commit_proposal",
            "skills.reject_proposal",
        ]],
    )?;
    expect(
        role_names::CODING_ORCHESTRATOR,
        &[&write, &web, &read, EXECUTION_TOOLS],
        &[],
    )?;
    expect(
        role_names::RESEARCH_ORCHESTRATOR,
        &[&web, &registries, &read],
        &[&write, EXECUTION_TOOLS],
    )?;
    expect(
        role_names::ANALYSIS_ORCHESTRATOR,
        &[&read, DOD_READ_TOOLS],
        &[&write, &web, &registries, EXECUTION_TOOLS],
    )?;
    Ok(())
}

#[test]
fn selection_data_identifies_every_orchestrator() -> TestResult {
    let roster = roster()?;
    let generic: Vec<&str> = roster
        .entries()
        .filter(|entry| entry.generic)
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(
        generic,
        [role_names::ROOT_ORCHESTRATOR, role_names::UIA_WORKER]
    );
    for orchestrator in orchestrators(&roster) {
        let name = &orchestrator.name;
        // Der generische Root nimmt, was sonst niemand beansprucht; eigene
        // Auftragsarten würden ihn mit den Fachgebieten konkurrieren lassen.
        if orchestrator.generic {
            continue;
        }
        assert!(!orchestrator.task_kinds.is_empty(), "{name}: task_kinds");
        assert!(!orchestrator.keywords.is_empty(), "{name}: keywords");
        if orchestrator.is_custom() {
            assert!(
                !orchestrator.task_kinds.iter().any(|kind| kind == "coding"),
                "{name} konkurriert mit dem coding-orchestrator"
            );
        }
    }
    Ok(())
}

/// A declared edge is evidence about the definitions only. Live target
/// visibility (including custom workers), grants and registry checks belong
/// to the controller. This fixture gives no participant a new capability.
#[test]
fn compiled_coding_and_implementation_routes_have_distinct_write_evidence() -> TestResult {
    use harw_authority::Permission;
    let roster = roster()?;
    let coding = entry(&roster, role_names::CODING_ORCHESTRATOR)?;
    let implementation = entry(&roster, "implementation-orchestrator")?;
    let writer = entry(&roster, "rust-implementer")?;
    let executor = entry(&roster, role_names::EXECUTOR)?;
    let declared = |parent: &RosterEntry, worker: &RosterEntry| {
        parent.ir.spawn.delegation_targets.as_ref()
            .is_some_and(|names| names.contains(&worker.name))
    };
    let admits = |target: &RosterEntry, tool: &str| {
        target.tools.iter().any(|name| name == tool)
    };

    assert!(coding.task_kinds.iter().any(|kind| kind == "coding"));
    assert!(implementation.task_kinds.iter().any(|kind| kind == "implementation"));
    for leader in [coding, implementation] {
        assert_eq!(leader.role, AgentRoleId::ChildOrchestrator);
        assert!(passes_on(leader, "fs.write"));
        assert!(!admits(leader, "fs.write"));
        assert!(declared(leader, executor));
    }
    assert!(declared(implementation, writer));
    assert!(!declared(coding, writer));
    assert_eq!(writer.role, AgentRoleId::Worker);
    assert!(admits(writer, "fs.write"));
    assert!(writer.required_tools.iter().any(|name| name == "fs.write"));
    assert!(writer.required_permissions.contains(Permission::WriteWorkspace));
    assert!(!admits(writer, "shell.exec"));
    assert!(admits(executor, "shell.exec"));
    assert!(!admits(executor, "fs.write"));
    assert!(!admits(executor, "fs.edit"));
    Ok(())
}

#[test]
fn workers_name_the_tools_they_cannot_work_without() -> TestResult {
    let roster = roster()?;
    for (name, tool) in [
        (role_names::EXECUTOR, "shell.exec"),
        (role_names::ASSIGNED_READER, "fs.read"),
        (role_names::MEMORY_STEWARD, "fs.write"),
        (role_names::UIA_WRITER, "fs.write"),
        (role_names::UIA_LATEX_WRITER, "fs.write"),
        (role_names::RESEARCHER_WEB, "web.fetch"),
        ("intel-web-researcher", "web.fetch"),
        (role_names::SECURITY_EGRESS_TRIAGE, "dod.finding"),
        (role_names::SECURITY_BASELINE_TRIAGE, "dod.finding"),
        (role_names::SECURITY_STRUCTURE_TRIAGE, "dod.finding"),
        (role_names::SECURITY_ENDPOINT_TRIAGE, "dod.finding"),
        ("business-author", "fs.write"),
        ("latex-writer", "fs.write"),
        ("refactorer", "fs.write"),
        ("rust-implementer", "fs.write"),
        ("slides-builder", "fs.write"),
        ("synthesis-writer", "fs.write"),
        ("test-engineer", "fs.write"),
        ("test-engineer", "cargo.test_one"),
    ] {
        let worker = entry(&roster, name)?;
        assert!(
            worker
                .required_tools
                .iter()
                .any(|required| required == tool),
            "{name}: requires ohne {tool}"
        );
        for required in &worker.required_tools {
            assert!(
                worker.tools.contains(required),
                "{name}: {required} überlebt die Klemme nicht"
            );
        }
    }
    let engineer = entry(&roster, "test-engineer")?;
    assert!(engineer.tools.iter().any(|tool| tool == "cargo.test_one"));
    Ok(())
}
