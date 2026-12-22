//! `[selection]`, `delegation.pass_on_tools` and the narrowing of
//! `delegation.targets` and `spawn.child_orchestrators`: lowering, digests,
//! inheritance and clamping, each for the typed IR and for the legacy view.

mod common;

use common::{TestError, TestResult, ctx};
use harw_agent_dsl::diagnostics::{Diagnostics, SourceFile};
use harw_agent_dsl::ids::DefinitionId;
use harw_agent_dsl::ir_v2::{AgentIr, Selection};
use harw_agent_dsl::layers::DefinitionLayer;
use harw_agent_dsl::lower_v2::{LowerSources, compile_agent};
use harw_agent_dsl::parse::parse_toml;
use harw_agent_dsl::resolve::resolve_definition;
use harw_agent_dsl::{ExecutableAgentIr, lower};
use time::OffsetDateTime;

const TARGET: &str = "acme.agent.t@1";
const BASE: &str = "acme.agent.base@1";
const EXTENDS_BASE: &str = "extends = { id = \"acme.agent.base@1\" }";
const ORCHESTRATOR: &str = "child-orchestrator";

/// Tables a base or a lower layer states and that the tests narrow.
const WIDE: &str = "[delegation]\ntargets = [\"explorer\", \"executor\"]\n\n[spawn]\nmax_depth = 2\nchild_orchestrators = [\"coding\", \"research\"]\n";

type Layer = (DefinitionLayer, String);

/// One definition: `header` holds extra top-level keys, `body` tables.
fn definition(id: &str, role: &str, header: &str, body: &str) -> String {
    format!(
        "schema = \"harwness.agent/v1\"\nid = \"{id}\"\nversion = \"1.0.0\"\nrole = \"{role}\"\nspecialization = \"t\"\n{header}\n\n{body}\n"
    )
}

/// The base in the lowest layer and the target in the layers above it.
fn over_base(base: &str, targets: &[(&str, &str)]) -> Vec<Layer> {
    let mut layers = vec![(
        DefinitionLayer::BuiltIn,
        definition(BASE, ORCHESTRATOR, "", base),
    )];
    layers.extend(stack(ORCHESTRATOR, targets));
    layers
}

/// The target as `(header, body)` per layer, lowest first.
fn stack(role: &str, targets: &[(&str, &str)]) -> Vec<Layer> {
    [DefinitionLayer::UserGlobal, DefinitionLayer::Project]
        .into_iter()
        .zip(targets)
        .map(|(layer, (header, body))| (layer, definition(TARGET, role, header, body)))
        .collect()
}

fn compile_typed(layers: &[Layer]) -> TestResult<Result<AgentIr, Diagnostics>> {
    let files: Vec<SourceFile> = layers
        .iter()
        .enumerate()
        .map(|(index, (layer, text))| {
            SourceFile::new(
                *layer,
                format!("agents/{index}/definition.toml"),
                text.as_str(),
            )
        })
        .collect();
    let target = DefinitionId::parse(TARGET)?;
    Ok(compile_agent(
        &target,
        &LowerSources::new(&files),
        OffsetDateTime::UNIX_EPOCH,
    ))
}

fn compile_legacy(layers: &[Layer]) -> TestResult<ExecutableAgentIr> {
    let mut parsed = Vec::with_capacity(layers.len());
    for (layer, text) in layers {
        parsed.push((*layer, parse_toml(text)?));
    }
    let target = DefinitionId::parse(TARGET)?;
    let resolved = resolve_definition(&target, &parsed, OffsetDateTime::UNIX_EPOCH)?;
    Ok(lower(&resolved)?)
}

/// Both lowerings of the target; they must agree on every value of this file.
fn compile(layers: &[Layer]) -> TestResult<AgentIr> {
    let ir = compile_typed(layers)?
        .map_err(|diagnostics| TestError::Unexpected(diagnostics.to_string()))?;
    assert!(ir.verify_snapshot());
    assert_same_view(&ExecutableAgentIr::from(&ir), &compile_legacy(layers)?);
    Ok(ir)
}

fn compile_one(role: &str, body: &str) -> TestResult<AgentIr> {
    compile(&stack(role, &[("", body)]))
}

fn assert_same_view(left: &ExecutableAgentIr, right: &ExecutableAgentIr) {
    let (left_spawn, right_spawn) = (left.spawn_contract(), right.spawn_contract());
    assert_eq!(left.selection(), right.selection());
    assert_eq!(left_spawn.pass_on_tools(), right_spawn.pass_on_tools());
    assert_eq!(
        left_spawn.delegation_targets(),
        right_spawn.delegation_targets()
    );
    assert_eq!(
        left_spawn.child_orchestrators(),
        right_spawn.child_orchestrators()
    );
    assert_eq!(
        left_spawn.child_orchestrators_stated(),
        right_spawn.child_orchestrators_stated()
    );
    assert_eq!(left.snapshot_id(), right.snapshot_id());
}

/// Clamps both forms and checks that they agree.
fn clamp(
    own: &AgentIr,
    ceiling: &AgentIr,
    extra_allowed: &[&str],
    extra_pass_on: &[&str],
) -> AgentIr {
    let typed = own.clamped_to_with_pass_on(ceiling, extra_allowed, extra_pass_on);
    let legacy = ExecutableAgentIr::from(own).clamped_to_with_pass_on(
        &ExecutableAgentIr::from(ceiling),
        extra_allowed,
        extra_pass_on,
    );
    assert!(typed.verify_snapshot());
    assert_same_view(&ExecutableAgentIr::from(&typed), &legacy);
    typed
}

fn json(ir: &AgentIr) -> TestResult<String> {
    serde_json::to_string(ir).map_err(ctx("serialize"))
}

fn targets_of(ir: &AgentIr) -> TestResult<&[String]> {
    ir.spawn
        .delegation_targets
        .as_deref()
        .ok_or(TestError::Missing("delegation targets"))
}

// ── Lowering and digests ─────────────────────────────────────────────────

#[test]
fn test_all_fields_lower_and_survive_serde() -> TestResult {
    let ir = compile_one(
        ORCHESTRATOR,
        "[tools]\nadmitted = [\"fs.read\"]\nforbidden = [\"shell.exec\"]\n\n[selection]\ntask_kinds = [\"coding\"]\nkeywords = [\"code\", \"Refactoring\"]\ngeneric = true\nrequires = [\"fs.read\"]\n\n[delegation]\ntargets = [\"executor\"]\npass_on_tools = [\"shell.exec\", \"fs.write\"]\n",
    )?;
    assert_eq!(
        ir.selection,
        Some(Selection {
            task_kinds: vec!["coding".to_owned()],
            keywords: vec!["code".to_owned(), "Refactoring".to_owned()],
            generic: true,
            requires: vec!["fs.read".to_owned()],
        })
    );
    assert_eq!(ir.spawn.pass_on_tools, ["shell.exec", "fs.write"]);
    assert_eq!(targets_of(&ir)?, ["executor"]);
    assert!(ir.trace.diagnostics.is_empty());

    // Passing a tool on never admits it for the agent itself.
    assert_eq!(ir.tools.admitted, ["fs.read"]);
    assert_eq!(ir.permissions.tools, ["fs.read"]);
    assert!(!ir.permissions.shell && !ir.permissions.filesystem.write);

    let back: AgentIr = serde_json::from_str(&json(&ir)?).map_err(ctx("deserialize"))?;
    assert_eq!(back, ir);
    assert!(back.verify_snapshot());
    Ok(())
}

#[test]
fn test_required_tool_may_be_a_granted_work_driver_tool() -> TestResult {
    let layers = stack(
        ORCHESTRATOR,
        &[(
            "",
            "[delegation]\ntargets = [\"executor\"]\n\n[work_driver]\nworker_role = \"executor\"\n\n[selection]\nrequires = [\"work_driver.enqueue\"]\n",
        )],
    );
    let ir = compile_typed(&layers)?
        .map_err(|diagnostics| TestError::Unexpected(diagnostics.to_string()))?;
    assert!(
        ir.selection
            .is_some_and(|selection| selection.requires == ["work_driver.enqueue"])
    );
    Ok(())
}

#[test]
fn test_unset_fields_are_absent_from_the_json() -> TestResult {
    let silent = [
        compile_one("worker", "[tools]\nadmitted = [\"fs.read\"]\n")?,
        compile_one("user-interface", "[spawn]\nmax_depth = 2\n")?,
        // Only a user-interface agent distinguishes missing from `[]`.
        compile_one("worker", "[spawn]\nchild_orchestrators = []\n")?,
        compile_one(ORCHESTRATOR, "[spawn]\nchild_orchestrators = []\n")?,
    ];
    for ir in &silent {
        let json = json(ir)?;
        for key in ["selection", "pass_on_tools", "child_orchestrators_stated"] {
            assert!(!json.contains(&format!("\"{key}\"")), "{key}: {json}");
        }
        assert!(!ir.spawn.child_orchestrators_stated);
    }
    Ok(())
}

#[test]
fn test_every_new_field_changes_both_digests() -> TestResult {
    let tools = "[tools]\nadmitted = [\"fs.read\"]\n\n";
    let mut digests = Vec::new();
    for body in [
        "",
        "[selection]\n",
        "[selection]\ntask_kinds = [\"coding\"]\n",
        "[selection]\nkeywords = [\"coding\"]\n",
        "[selection]\ngeneric = true\n",
        "[selection]\nrequires = [\"fs.read\"]\n",
        "[delegation]\npass_on_tools = [\"fs.read\"]\n",
    ] {
        let ir = compile_one(ORCHESTRATOR, &format!("{tools}{body}"))?;
        let digest = (
            ir.compute_snapshot().digest,
            ExecutableAgentIr::from(&ir).snapshot_id().to_string(),
        );
        for (typed, legacy) in &digests {
            assert_ne!(typed, &digest.0, "{body}");
            assert_ne!(legacy, &digest.1, "{body}");
        }
        digests.push(digest);
    }

    // The lists are sets: their order is no content.
    let ordered = |left: &str, right: &str| {
        format!(
            "[selection]\ntask_kinds = [\"{left}\", \"{right}\"]\nkeywords = [\"{left}\", \"{right}\"]\n\n[delegation]\npass_on_tools = [\"{left}\", \"{right}\"]\n"
        )
    };
    let first = compile_one(ORCHESTRATOR, &ordered("a", "b"))?;
    let second = compile_one(ORCHESTRATOR, &ordered("b", "a"))?;
    assert_eq!(first.snapshot, second.snapshot);
    assert_eq!(
        ExecutableAgentIr::from(&first).snapshot_id(),
        ExecutableAgentIr::from(&second).snapshot_id()
    );
    Ok(())
}

#[test]
fn test_user_interface_distinguishes_missing_from_empty_child_orchestrators() -> TestResult {
    let missing = compile_one("user-interface", "[spawn]\n")?;
    let empty = compile_one("user-interface", "[spawn]\nchild_orchestrators = []\n")?;
    assert!(!missing.spawn.child_orchestrators_stated);
    assert!(empty.spawn.child_orchestrators_stated);
    assert!(empty.spawn.child_orchestrators.is_empty());
    assert_ne!(missing.snapshot, empty.snapshot);
    assert_ne!(
        ExecutableAgentIr::from(&missing).snapshot_id(),
        ExecutableAgentIr::from(&empty).snapshot_id()
    );
    Ok(())
}

#[test]
fn test_legacy_lowering_never_reads_ill_typed_targets_as_no_filter() -> TestResult {
    let layers = |body| stack(ORCHESTRATOR, &[("", body)]);
    let ill_typed = compile_legacy(&layers("[delegation]\ntargets = \"explorer\"\n"))?;
    assert_eq!(
        ill_typed.spawn_contract().delegation_targets(),
        Some([].as_slice())
    );
    let absent = compile_legacy(&layers("[delegation]\npass_on_tools = [\"fs.read\"]\n"))?;
    assert_eq!(absent.spawn_contract().delegation_targets(), None);
    Ok(())
}

// ── Inheritance ──────────────────────────────────────────────────────────

/// Own statements for both inherited lists.
fn narrowed(targets: &[&str], child_orchestrators: &[&str]) -> String {
    format!(
        "[delegation]\ntargets = {targets:?}\n\n[spawn]\nchild_orchestrators = {child_orchestrators:?}\n"
    )
}

const NARROWINGS: [(&[&str], &[&str]); 2] = [(&["explorer"], &["research"]), (&[], &[])];

#[test]
fn test_own_lists_replace_the_inherited_ones_through_extends() -> TestResult {
    for (targets, orchestrators) in NARROWINGS {
        let own = narrowed(targets, orchestrators);
        let ir = compile(&over_base(WIDE, &[(EXTENDS_BASE, own.as_str())]))?;
        assert_eq!(targets_of(&ir)?, targets);
        assert_eq!(ir.spawn.child_orchestrators, orchestrators);
        assert_eq!(
            ir.spawn.max_depth,
            Some(2),
            "the rest of `[spawn]` is inherited"
        );
    }
    let silent = compile(&over_base(WIDE, &[(EXTENDS_BASE, "")]))?;
    assert_eq!(targets_of(&silent)?, ["explorer", "executor"]);
    assert_eq!(silent.spawn.child_orchestrators, ["coding", "research"]);
    Ok(())
}

#[test]
fn test_a_higher_layer_replaces_all_four_values_it_states() -> TestResult {
    let lower = format!(
        "{}\n[selection]\ntask_kinds = [\"coding\", \"review\"]\nkeywords = [\"code\"]\ngeneric = true\n",
        WIDE.replace(
            "[delegation]\n",
            "[delegation]\npass_on_tools = [\"shell.exec\", \"fs.write\"]\n"
        )
    );
    for (targets, orchestrators) in NARROWINGS {
        for (pass_on, selection, expected) in [
            (
                &["fs.write"][..],
                "[selection]\ntask_kinds = [\"review\"]\n",
                Selection {
                    task_kinds: vec!["review".to_owned()],
                    ..Selection::default()
                },
            ),
            (&[][..], "[selection]\n", Selection::default()),
        ] {
            let higher = format!(
                "{}\n{selection}",
                narrowed(targets, orchestrators).replace(
                    "[delegation]\n",
                    &format!("[delegation]\npass_on_tools = {pass_on:?}\n")
                )
            );
            let ir = compile(&stack(
                ORCHESTRATOR,
                &[("", lower.as_str()), ("", higher.as_str())],
            ))?;
            assert_eq!(targets_of(&ir)?, targets);
            assert_eq!(ir.spawn.child_orchestrators, orchestrators);
            assert_eq!(ir.spawn.pass_on_tools, pass_on);
            // Replaced as a whole: `generic` and the keywords do not linger.
            assert_eq!(ir.selection, Some(expected));
            assert_eq!(ir.spawn.max_depth, Some(2));
        }
    }

    let silent = compile(&stack(ORCHESTRATOR, &[("", lower.as_str()), ("", "")]))?;
    assert_eq!(silent.spawn.pass_on_tools, ["shell.exec", "fs.write"]);
    assert!(silent.selection.is_some_and(|selection| selection.generic));
    Ok(())
}

#[test]
fn test_spawn_contract_alias_narrows_an_inherited_spawn_table() -> TestResult {
    let own = "[spawn_contract]\nchild_orchestrators = []\n";
    let ir = compile(&over_base(WIDE, &[(EXTENDS_BASE, own)]))?;
    assert!(ir.spawn.child_orchestrators.is_empty());
    assert_eq!(ir.spawn.max_depth, Some(2));

    let layered = compile(&stack(ORCHESTRATOR, &[("", WIDE), ("", own)]))?;
    assert!(layered.spawn.child_orchestrators.is_empty());

    // One source with both names is still an error, also over a base.
    let both = format!("[spawn]\nchild_orchestrators = []\n\n{own}");
    let Err(diagnostics) = compile_typed(&over_base(WIDE, &[(EXTENDS_BASE, both.as_str())]))?
    else {
        return Err(TestError::Unexpected(
            "a source with both spawn tables lowered".to_owned(),
        ));
    };
    assert!(
        diagnostics.contains_code("HARW-SCHEMA-005"),
        "{diagnostics}"
    );
    Ok(())
}

#[test]
fn test_selection_and_pass_on_tools_are_not_inherited_through_extends() -> TestResult {
    let base = "[selection]\ntask_kinds = [\"coding\"]\ngeneric = true\n\n[delegation]\ntargets = [\"explorer\"]\npass_on_tools = [\"shell.exec\"]\n";
    let silent = compile(&over_base(base, &[(EXTENDS_BASE, "")]))?;
    assert_eq!(silent.selection, None);
    assert!(silent.spawn.pass_on_tools.is_empty());
    assert_eq!(targets_of(&silent)?, ["explorer"], "targets are inherited");

    let own =
        "[selection]\nkeywords = [\"code\"]\n\n[delegation]\npass_on_tools = [\"fs.write\"]\n";
    let stated = compile(&over_base(base, &[(EXTENDS_BASE, own)]))?;
    assert_eq!(
        stated.selection,
        Some(Selection {
            keywords: vec!["code".to_owned()],
            ..Selection::default()
        })
    );
    assert_eq!(stated.spawn.pass_on_tools, ["fs.write"]);
    assert_eq!(targets_of(&stated)?, ["explorer"]);
    Ok(())
}

/// A higher layer that repeats `extends` runs the base chain again; it must
/// not bring back what a lower layer narrowed.
#[test]
fn test_repeated_extends_keeps_what_a_lower_layer_narrowed() -> TestResult {
    for (targets, orchestrators) in NARROWINGS {
        let own = format!(
            "{}\n[selection]\ntask_kinds = [\"coding\"]\n",
            narrowed(targets, orchestrators).replace(
                "[delegation]\n",
                "[delegation]\npass_on_tools = [\"fs.write\"]\n"
            )
        );
        let ir = compile(&over_base(
            WIDE,
            &[(EXTENDS_BASE, own.as_str()), (EXTENDS_BASE, "")],
        ))?;
        assert_eq!(targets_of(&ir)?, targets);
        assert_eq!(ir.spawn.child_orchestrators, orchestrators);
        assert_eq!(ir.spawn.pass_on_tools, ["fs.write"]);
        assert!(
            ir.selection
                .is_some_and(|selection| selection.task_kinds == ["coding"])
        );
    }
    Ok(())
}

/// Same, with a base that itself patches the list; its own list comes from a
/// further base or from a mixin.
#[test]
fn test_repeated_extends_ignores_patches_of_the_base_on_narrowed_lists() -> TestResult {
    let source = "[delegation]\ntargets = [\"explorer\"]\n";
    let patch = "[patch.delegation.targets]\nappend = [\"executor\"]\n";
    let root = definition("acme.agent.root@1", ORCHESTRATOR, "", source);
    let mixin = definition("acme.mixin.m@1", ORCHESTRATOR, "", source)
        .replace("harwness.agent/v1", "harwness.mixin/v1");
    for (origin, header) in [
        (root, "extends = { id = \"acme.agent.root@1\" }"),
        (mixin, "mixins = [{ id = \"acme.mixin.m@1\" }]"),
    ] {
        let below = [
            (DefinitionLayer::BuiltIn, origin),
            (
                DefinitionLayer::BuiltIn,
                definition(BASE, ORCHESTRATOR, header, patch),
            ),
        ];
        let with = |targets: &[(&str, &str)]| {
            let mut layers = below.to_vec();
            layers.extend(stack(ORCHESTRATOR, targets));
            layers
        };
        let wide = compile(&with(&[(EXTENDS_BASE, ""), (EXTENDS_BASE, "")]))?;
        assert_eq!(targets_of(&wide)?, ["explorer", "executor"], "{header}");
        for (own, expected) in [("[\"explorer\"]", &["explorer"][..]), ("[]", &[][..])] {
            let own = format!("[delegation]\ntargets = {own}\n");
            let ir = compile(&with(&[(EXTENDS_BASE, own.as_str()), (EXTENDS_BASE, "")]))?;
            assert_eq!(targets_of(&ir)?, expected, "{header}");
        }
    }
    Ok(())
}

#[test]
fn test_mixins_and_patches_still_contribute_targets_and_child_orchestrators() -> TestResult {
    let mixin = definition("acme.mixin.m@1", ORCHESTRATOR, "", WIDE)
        .replace("harwness.agent/v1", "harwness.mixin/v1");
    let header = "mixins = [{ id = \"acme.mixin.m@1\" }]";
    let with = |body: &str| {
        let mut layers = vec![(DefinitionLayer::BuiltIn, mixin.clone())];
        layers.extend(stack(ORCHESTRATOR, &[(header, body)]));
        layers
    };
    let patched = compile(&with(
        "[patch.delegation.targets]\nremove = [\"executor\"]\n\n[patch.spawn.child_orchestrators]\nappend = [\"analysis\"]\n",
    ))?;
    assert_eq!(targets_of(&patched)?, ["explorer"]);
    assert_eq!(
        patched.spawn.child_orchestrators,
        ["coding", "research", "analysis"]
    );
    let own = compile(&with(&narrowed(&[], &[])))?;
    assert!(targets_of(&own)?.is_empty());
    assert!(own.spawn.child_orchestrators.is_empty());
    Ok(())
}

#[test]
fn test_replaced_lists_are_not_reported_as_shadowed() -> TestResult {
    let own = narrowed(&["explorer"], &[]);
    let ir = compile(&over_base(WIDE, &[(EXTENDS_BASE, own.as_str())]))?;
    assert!(
        ir.trace.diagnostics.is_empty(),
        "{}",
        Diagnostics::from(ir.trace.diagnostics)
    );

    // Everything else keeps the base's value and the warning.
    for (base, own, table) in [
        ("[work]\nmode = \"base\"", "[work]\nmode = \"own\"", "work"),
        (
            "[spawn]\nmax_depth = 2",
            "[spawn]\nmax_depth = 1\nchild_orchestrators = []",
            "spawn",
        ),
    ] {
        let ir = compile(&over_base(base, &[(EXTENDS_BASE, own)]))?;
        assert!(
            ir.trace.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "HARW-RESOLVE-004" && diagnostic.path.as_deref() == Some(table)
            }),
            "{table}"
        );
    }
    Ok(())
}

// ── Clamping ─────────────────────────────────────────────────────────────

#[test]
fn test_clamp_keeps_only_pass_on_tools_the_ceiling_holds_or_passes_on() -> TestResult {
    let ceiling = compile_one(
        ORCHESTRATOR,
        "[tools]\nadmitted = [\"fs.read\"]\n\n[delegation]\ntargets = [\"explorer\"]\npass_on_tools = [\"shell.exec\"]\n",
    )?;
    let own = compile_one(
        ORCHESTRATOR,
        "[tools]\nadmitted = [\"fs.read\", \"fs.write\"]\n\n[selection]\nrequires = [\"fs.write\"]\n\n[delegation]\ntargets = [\"executor\"]\npass_on_tools = [\"web.fetch\", \"shell.exec\", \"fs.read\"]\n",
    )?;

    let clamped = clamp(&own, &ceiling, &[], &[]);
    assert_eq!(clamped.spawn.pass_on_tools, ["shell.exec", "fs.read"]);
    assert_eq!(clamped.tools.admitted, ["fs.read"]);
    // Selection data and targets stay the agent's own: a required tool the
    // clamp removed must remain visible as missing.
    assert_eq!(clamped.selection, own.selection);
    assert_eq!(targets_of(&clamped)?, ["executor"]);
    assert_eq!(own.clamped_to(&ceiling), clamped);
    assert_eq!(own.clamped_to_with(&ceiling, &[]), clamped);

    let extra_allowed = clamp(&own, &ceiling, &["web.fetch", "fs.write"], &[]);
    assert_eq!(extra_allowed.spawn.pass_on_tools, ["shell.exec", "fs.read"]);
    assert_eq!(extra_allowed.tools.admitted, ["fs.read", "fs.write"]);

    let extra_pass_on = clamp(&own, &ceiling, &[], &["web.fetch", "fs.edit"]);
    assert_eq!(
        extra_pass_on.spawn.pass_on_tools,
        ["web.fetch", "shell.exec", "fs.read"],
        "never more than the agent states itself"
    );
    assert_eq!(extra_pass_on.tools.admitted, ["fs.read"]);
    Ok(())
}

#[test]
fn test_clamp_treats_the_wildcard_as_a_limit_not_as_a_name() -> TestResult {
    let root = |names: &[&str]| {
        compile_one(
            "root-orchestrator",
            &format!("[spawn]\nchild_orchestrators = {names:?}\n"),
        )
    };
    for (own, ceiling, expected) in [
        (
            &["coding", "research"][..],
            &["*"][..],
            &["coding", "research"][..],
        ),
        (&["*", "coding"][..], &["coding"][..], &["coding"][..]),
        (&["*"][..], &["coding"][..], &[][..]),
        (&["*"][..], &["*"][..], &["*"][..]),
        (&["coding"][..], &[][..], &[][..]),
    ] {
        let clamped = clamp(&root(own)?, &root(ceiling)?, &[], &[]);
        assert_eq!(clamped.spawn.child_orchestrators, expected);
    }
    // Only the runtime expands the wildcard; by itself it grants no name.
    let any = ExecutableAgentIr::from(&root(&["*"])?);
    assert!(!any.spawn_contract().permits_child_orchestrator("coding"));
    Ok(())
}

#[test]
fn test_clamp_keeps_an_unstated_user_interface_below_a_stated_ceiling() -> TestResult {
    let uia = |body: &str| compile_one("user-interface", body);
    let unstated = uia("")?;
    let none = uia("[spawn]\nchild_orchestrators = []\n")?;
    let named = uia("[spawn]\nchild_orchestrators = [\"coding\"]\n")?;
    let any = uia("[spawn]\nchild_orchestrators = [\"*\"]\n")?;
    for (own, ceiling, stated) in [
        // Otherwise the runtime default would exceed the ceiling later.
        (&unstated, &none, true),
        (&unstated, &named, true),
        (&unstated, &any, false),
        (&unstated, &unstated, false),
        (&none, &any, true),
        (&none, &unstated, true),
    ] {
        let clamped = clamp(own, ceiling, &[], &[]);
        assert_eq!(clamped.spawn.child_orchestrators_stated, stated);
        assert!(clamped.spawn.child_orchestrators.is_empty());
    }
    let worker = compile_one("worker", "")?;
    assert!(
        !clamp(&worker, &none, &[], &[])
            .spawn
            .child_orchestrators_stated
    );
    Ok(())
}
