//! `RightsCheck`: manifest ≤ base role ≤ author ceiling.

use std::collections::BTreeSet;

use harw_agent_dsl::Diagnostics;
use harw_agent_dsl::classify::reclassify_permissions;
use harw_agent_dsl::diagnostics::DiagnosticCode;
use harw_agent_dsl::ir_v2::ANY_CHILD_ORCHESTRATOR;
use harw_agent_dsl::lower_v2::WORK_DRIVER_TOOLS;

use super::Pass;
use crate::builtins::builtin_defaults;
use crate::codes;
use crate::rights::{BuiltinCeilings, RightsDelta, RightsSet, delta};
use crate::unit::{CompileUnit, RightsFlow};

/// Re-classifies the permission manifest from the capability catalog and
/// checks it against the base role and the optional author ceiling.
///
/// # Description
/// One exemption from the base role: a definition whose IR carries a
/// `[work_driver]` section may hold `work_driver.enqueue`, `.status` and
/// `.stop` (the tools lowering grants it). The author ceiling has no such
/// exemption.
#[derive(Debug, Clone, Copy)]
pub struct RightsCheck<'a> {
    /// The built-in roles and bases.
    pub ceilings: &'a BuiltinCeilings,
    /// The author ceiling of this build, if any.
    pub author: Option<&'a RightsSet>,
}

impl Pass for RightsCheck<'_> {
    fn name(&self) -> &'static str {
        "rights-check"
    }

    fn run(&self, unit: &mut CompileUnit) -> Diagnostics {
        let mut diagnostics = Diagnostics::new();
        // Unknown tools keep their label classification here;
        // `ReachableTools` reports them (HARW-BUILD-003, with suggestions).
        // They must also be left out of the widening checks below: a base
        // role's ceiling never lists a nonexistent tool either, so an
        // unrecognized (e.g. mistyped) tool name would otherwise look like a
        // widening and fail with HARW-BUILD-004 here — which stops the pass
        // pipeline before `ReachableTools` ever runs, hiding the real,
        // suggestion-bearing diagnostic behind a misleading one.
        let unknown: BTreeSet<String> =
            reclassify_permissions(&mut unit.ir, builtin_defaults().tool_classifier())
                .into_iter()
                .collect();
        let manifest = RightsSet::claimed_by(&unit.ir);
        let known = RightsSet {
            tools: manifest.tools.difference(&unknown).cloned().collect(),
            ..manifest.clone()
        };
        let handoffs: BTreeSet<String> = unit
            .child_names()
            .into_iter()
            .map(|(name, _)| name)
            .collect();

        let base = self.ceilings.ceiling_for(&unit.ir);
        let mut flow = RightsFlow {
            manifest: manifest.clone(),
            base: base.clone(),
            ceiling: self.author.cloned(),
            ..RightsFlow::default()
        };
        match &base {
            None => diagnostics.push(unit.diagnostic(
                &codes::NO_BASE_ROLE,
                "role",
                format!(
                    "`{}` extends no built-in role that bounds a {:?} definition",
                    unit.name, unit.ir.role
                ),
            )),
            Some(base) => {
                let limit_rights =
                    limit_with_work_driver(&base.rights, unit.ir.work_driver.is_some());
                flow.over_base = delta(&known, &limit_rights, &handoffs);
                // Holding the WorkDriver tools, or the write tools of a generic
                // writing worker, does not allow passing them on.
                flow.over_base.added_pass_on_tools = base.added_pass_on_tools(&known);
                flow.narrowed_tools = base
                    .rights
                    .tools
                    .difference(&manifest.tools)
                    .cloned()
                    .collect();
                let limit = format!("its base role `{}` ({})", base.base_role, base.reason);
                report(
                    &mut diagnostics,
                    unit,
                    &codes::WIDENS_BASE_ROLE,
                    &flow.over_base,
                    &limit,
                );
            }
        }
        if let Some(author) = self.author {
            flow.over_ceiling = delta(&known, author, &handoffs);
            report(
                &mut diagnostics,
                unit,
                &codes::EXCEEDS_AUTHOR_CEILING,
                &flow.over_ceiling,
                "the author ceiling",
            );
            if let Some(base) = &base {
                flow.base_over_ceiling = delta(&base.rights, author, &BTreeSet::new());
                if !flow.base_over_ceiling.is_empty() {
                    diagnostics.push(unit.diagnostic(
                        &codes::BASE_ABOVE_CEILING,
                        "extends",
                        format!(
                            "base role `{}` holds more than the author ceiling ({}); the difference is narrowed away",
                            base.base_role,
                            flow.base_over_ceiling.lines().join("; ")
                        ),
                    ));
                }
            }
        }
        unit.rights = Some(flow);
        diagnostics
    }
}

/// The rights a definition may claim from its base role: the base role's
/// own rights, plus the three WorkDriver tools if the definition has a
/// `[work_driver]` section.
///
/// # Description
/// Lowering appends [`WORK_DRIVER_TOOLS`] to `tools.admitted` of every
/// definition with a `[work_driver]` section, and no base role carries them.
/// The runtime roster makes the same exemption when it clamps a custom agent
/// under its base role (`harw_registry_defaults::roster`); without it here,
/// this pass would reject every WorkDriver orchestrator with HARW-BUILD-004
/// although the table is the way to ask for these tools. Only these three
/// names are exempt, only with the section; classes, depth, budget and
/// effort of the base stay as they are, so a class entering through another
/// tool is still reported. The exemption covers holding the tools only: a
/// definition that lists one in `pass_on_tools` is compared with the base
/// role's own rights.
fn limit_with_work_driver(base: &RightsSet, has_work_driver: bool) -> RightsSet {
    let mut limit = base.clone();
    if has_work_driver {
        limit
            .tools
            .extend(WORK_DRIVER_TOOLS.iter().map(|tool| (*tool).to_owned()));
    }
    limit
}

/// One diagnostic per widening, located at the offending value.
fn report(
    diagnostics: &mut Diagnostics,
    unit: &CompileUnit,
    code: &DiagnosticCode,
    delta: &RightsDelta,
    limit: &str,
) {
    for tool in &delta.added_tools {
        let span = unit.span_of_item("tools.admitted", tool);
        diagnostics.push(
            harw_agent_dsl::Diagnostic::new(
                code,
                format!("`{}` admits `{tool}`, which {limit} does not", unit.name),
            )
            .with_path("tools.admitted")
            .with_span(span),
        );
    }
    for tool in &delta.added_pass_on_tools {
        let path = "delegation.pass_on_tools";
        diagnostics.push(
            harw_agent_dsl::Diagnostic::new(
                code,
                format!(
                    "`{}` may pass on `{tool}`, which {limit} does not allow",
                    unit.name
                ),
            )
            .with_path(path)
            .with_span(unit.span_of_item(path, tool)),
        );
    }
    for entry in &delta.added_child_orchestrators {
        let path = "spawn.child_orchestrators";
        let started = if entry == ANY_CHILD_ORCHESTRATOR {
            format!("every child orchestrator (`{entry}`)")
        } else {
            format!("child orchestrator `{entry}`")
        };
        diagnostics.push(
            harw_agent_dsl::Diagnostic::new(
                code,
                format!(
                    "`{}` may start {started}, which {limit} does not allow",
                    unit.name
                ),
            )
            .with_path(path)
            .with_span(unit.span_of_item(path, entry)),
        );
    }
    if let Some((claimed, bound)) = delta.depth {
        diagnostics.push(unit.diagnostic(
            code,
            "spawn.max_depth",
            format!(
                "`{}` asks for max_depth {claimed}; {limit} allows {bound}",
                unit.name
            ),
        ));
    }
    if let Some((claimed, bound)) = delta.budget {
        diagnostics.push(unit.diagnostic(
            code,
            "spawn.budget.max_tokens",
            format!(
                "`{}` asks for max_tokens {claimed}; {limit} allows {bound}",
                unit.name
            ),
        ));
    }
    if let Some((claimed, bound)) = delta.effort {
        diagnostics.push(unit.diagnostic(
            code,
            "spawn.budget.effort_cap",
            format!(
                "`{}` asks for effort_cap {}; {limit} allows {}",
                unit.name,
                claimed.as_str(),
                bound.as_str()
            ),
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use harw_agent_dsl::diagnostics::SourceFile;
    use harw_agent_dsl::ids::DefinitionId;
    use harw_agent_dsl::ir_v2::AgentIr;
    use harw_agent_dsl::layers::DefinitionLayer;
    use harw_agent_dsl::{LowerSources, compile_agent};

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const WIDENS: &str = "HARW-BUILD-004";
    const EXCEEDS: &str = "HARW-BUILD-005";
    const EXTENDS_BASE: &str = "extends = { id = \"acme.agent.base@1\" }\n";

    /// What the base states: `fs.read` of its own, `web.fetch` to pass on and
    /// one child orchestrator.
    const BASE: &str = "[tools]\nadmitted = [\"fs.read\"]\n\n[delegation]\npass_on_tools = [\"web.fetch\"]\n\n[spawn]\nchild_orchestrators = [\"coding\"]\n";

    fn file(layer: DefinitionLayer, name: &str, role: &str, body: &str) -> SourceFile {
        SourceFile::new(
            layer,
            format!("agents/{name}/definition.toml"),
            format!(
                "schema = \"harwness.agent/v1\"\nid = \"acme.agent.{name}@1\"\nversion = \"1.0.0\"\nrole = \"{role}\"\nspecialization = \"{name}\"\n{body}\n"
            ),
        )
    }

    fn lower(files: &[SourceFile], name: &str) -> TestResult<AgentIr> {
        compile_agent(
            &DefinitionId::parse(&format!("acme.agent.{name}@1"))?,
            &LowerSources::new(files),
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .map_err(|diagnostics| diagnostics.to_string().into())
    }

    /// Runs the pass over a definition that extends [`BASE`] and states `body`.
    fn check(
        role: &str,
        body: &str,
        author: Option<&RightsSet>,
    ) -> TestResult<(Diagnostics, CompileUnit)> {
        let files = vec![
            file(DefinitionLayer::BuiltIn, "base", role, BASE),
            file(
                DefinitionLayer::UserGlobal,
                "t",
                role,
                &format!("{EXTENDS_BASE}\n{body}"),
            ),
        ];
        let roles = BTreeMap::from([("base".to_owned(), lower(&files, "base")?)]);
        let ceilings = BuiltinCeilings::from_parts(roles, Vec::new());
        let ir = lower(&files, "t")?;
        let mut unit = CompileUnit::new("t".to_owned(), ir, None, Arc::new(files));
        let diagnostics = RightsCheck {
            ceilings: &ceilings,
            author,
        }
        .run(&mut unit);
        Ok((diagnostics, unit))
    }

    /// `(path, message)` of every diagnostic with `code`.
    fn reported<'a>(diagnostics: &'a Diagnostics, code: &str) -> Vec<(&'a str, &'a str)> {
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == code)
            .map(|diagnostic| {
                (
                    diagnostic.path.as_deref().unwrap_or_default(),
                    diagnostic.message.as_str(),
                )
            })
            .collect()
    }

    #[test]
    fn test_additional_grants_over_the_base_role_are_named() -> TestResult {
        let (diagnostics, unit) = check(
            "child-orchestrator",
            "[delegation]\npass_on_tools = [\"fs.read\", \"web.fetch\", \"shell.exec\"]\n\n[spawn]\nchild_orchestrators = [\"coding\", \"research\"]\n",
            None,
        )?;
        assert_eq!(
            reported(&diagnostics, WIDENS),
            [
                (
                    "delegation.pass_on_tools",
                    "`t` may pass on `shell.exec`, which its base role `base` (extends) does not allow"
                ),
                (
                    "spawn.child_orchestrators",
                    "`t` may start child orchestrator `research`, which its base role `base` (extends) does not allow"
                ),
            ]
        );
        // The span is the entry itself, in the target's own file.
        for (path, item) in [
            ("delegation.pass_on_tools", "delegation.pass_on_tools[2]"),
            ("spawn.child_orchestrators", "spawn.child_orchestrators[1]"),
        ] {
            let diagnostic = diagnostics
                .iter()
                .find(|diagnostic| diagnostic.path.as_deref() == Some(path))
                .ok_or(path)?;
            assert!(diagnostic.span.is_some(), "{path}");
            assert_eq!(diagnostic.span, unit.sources[1].span_of(item));
        }
        let flow = unit.rights.ok_or("rights flow")?;
        assert_eq!(flow.over_base.added_pass_on_tools, ["shell.exec"]);
        assert_eq!(flow.over_base.added_child_orchestrators, ["research"]);
        Ok(())
    }

    #[test]
    fn test_the_wildcard_exceeds_a_base_role_with_a_list() -> TestResult {
        let (diagnostics, _) = check(
            "root-orchestrator",
            "[spawn]\nchild_orchestrators = [\"*\"]\n",
            None,
        )?;
        assert_eq!(
            reported(&diagnostics, WIDENS),
            [(
                "spawn.child_orchestrators",
                "`t` may start every child orchestrator (`*`), which its base role `base` (extends) does not allow"
            )]
        );
        Ok(())
    }

    #[test]
    fn test_the_statements_of_the_base_role_are_no_widening() -> TestResult {
        for body in [BASE, ""] {
            let (diagnostics, unit) = check("child-orchestrator", body, None)?;
            assert!(!diagnostics.has_errors(), "{diagnostics}");
            assert!(unit.rights.ok_or("rights flow")?.over_base.is_empty());
        }
        Ok(())
    }

    #[test]
    fn test_an_author_ceiling_without_the_grants_is_exceeded() -> TestResult {
        let mut author = RightsSet::ceiling(["fs.read".to_owned()], None, None, None);
        let (diagnostics, _) = check("child-orchestrator", BASE, Some(&author))?;
        assert_eq!(
            reported(&diagnostics, EXCEEDS),
            [
                (
                    "delegation.pass_on_tools",
                    "`t` may pass on `web.fetch`, which the author ceiling does not allow"
                ),
                (
                    "spawn.child_orchestrators",
                    "`t` may start child orchestrator `coding`, which the author ceiling does not allow"
                ),
            ]
        );
        assert!(reported(&diagnostics, WIDENS).is_empty());

        author.pass_on_tools.insert("web.fetch".to_owned());
        author
            .child_orchestrators
            .insert(ANY_CHILD_ORCHESTRATOR.to_owned());
        let (diagnostics, _) = check("child-orchestrator", BASE, Some(&author))?;
        assert!(!diagnostics.has_errors(), "{diagnostics}");
        Ok(())
    }

    #[test]
    fn test_a_user_interface_agent_may_state_every_child_orchestrator() -> TestResult {
        let files = vec![file(
            DefinitionLayer::UserGlobal,
            "uia",
            "user-interface",
            "\n[spawn]\nchild_orchestrators = [\"*\"]\n",
        )];
        let ceilings = BuiltinCeilings::from_parts(BTreeMap::new(), Vec::new());
        let ir = lower(&files, "uia")?;
        let mut unit = CompileUnit::new("uia".to_owned(), ir, None, Arc::new(files));
        let diagnostics = RightsCheck {
            ceilings: &ceilings,
            author: None,
        }
        .run(&mut unit);
        assert!(!diagnostics.has_errors(), "{diagnostics}");
        assert!(unit.rights.ok_or("rights flow")?.base.is_some());
        Ok(())
    }

    #[test]
    fn test_the_work_driver_exemption_does_not_cover_passing_on() -> TestResult {
        let (diagnostics, _) = check(
            "child-orchestrator",
            "[delegation]\ntargets = [\"executor\"]\npass_on_tools = [\"work_driver.enqueue\"]\n\n[work_driver]\nworker_role = \"executor\"\n",
            None,
        )?;
        assert_eq!(
            reported(&diagnostics, WIDENS),
            [(
                "delegation.pass_on_tools",
                "`t` may pass on `work_driver.enqueue`, which its base role `base` (extends) does not allow"
            )]
        );
        Ok(())
    }
}
