//! `ChildClosure`.

use std::collections::BTreeSet;

use harw_agent_artifact::AgentInput;
use harw_agent_dsl::ir_v2::AgentIr;
use harw_agent_dsl::roles::can_spawn;
use harw_agent_dsl::{Diagnostic, Diagnostics};

use super::Pass;
use crate::codes;
use crate::rights::{RightsSet, is_writing};
use crate::unit::{CompileUnit, CompiledChild};

/// A compiled child as the resolver returns it.
#[derive(Debug, Clone)]
pub struct ResolvedChild {
    /// The child's final IR.
    pub ir: AgentIr,
    /// The child's own agent entry first, then every entry below it.
    pub entries: Vec<AgentInput>,
    /// The child's v7 snapshot (hex).
    pub snapshot: String,
    /// The child's own (transitive) children.
    pub children: Vec<CompiledChild>,
    /// Provider features required by this child and its entire family.
    pub features: BTreeSet<String>,
}

/// Compiles a child agent by name (implemented by the driver).
pub trait ChildResolver {
    /// Compiles `name` as a child at `depth` below the compiled root.
    /// `stack` holds the names from the root to the parent (cycle guard).
    ///
    /// # Errors
    /// `Err(message)` if the name resolves to nothing, or the diagnostics of
    /// a child that does not compile, rendered as text.
    fn compile_child(
        &self,
        name: &str,
        depth: u32,
        stack: &[String],
    ) -> Result<ResolvedChild, String>;
}

/// Resolves every delegation target and child orchestrator, transitively,
/// adds each one's agent entry to the unit (the artifact stores every agent
/// as an entry in one bundle, with a shared payload pool) and checks
/// child ≤ parent.
///
/// # Description
/// "Child ≤ parent" covers what a parent passes down (DSL delegation
/// capabilities): the role matrix (`can_spawn`), the remaining depth, the
/// token budget, the effort cap and the authority capabilities. Depth mirrors
/// the runtime, which caps a child at min(inherited, depth + its own
/// `max_depth`): a child stating a larger value is no conflict, only the
/// family really embedded below the parent must fit its `max_depth`. Every
/// child checked its own subtree when it compiled, so this holds for each
/// ancestor's bound along the chain. Tool rights are *not*
/// compared with the parent's own tools: an orchestrator deliberately holds
/// fewer tools than the workers it starts. The one exception are the tools a
/// child cannot work without (`selection.requires`): the parent must hold
/// each of them or list it in `delegation.pass_on_tools`, because the child
/// could not start otherwise. Each child's tools are bounded by
/// its own base role (its own `RightsCheck`), and at runtime the runner
/// grants min(child manifest, parent's live rights).
///
/// Execution requirements go the other way: they are *unioned* upwards
/// (every child's requirements into the parent's, transitively), because the
/// target that admits the root artifact must be able to run every agent in
/// it (`ExecutionRequirements::union_child`).
pub struct ChildClosure<'a> {
    /// The resolver (the driver).
    pub resolver: &'a dyn ChildResolver,
    /// Names from the compiled root down to this unit's parent.
    pub stack: Vec<String>,
}

impl Pass for ChildClosure<'_> {
    fn name(&self) -> &'static str {
        "child-closure"
    }

    fn run(&self, unit: &mut CompileUnit) -> Diagnostics {
        let mut diagnostics = Diagnostics::new();
        let mut stack = self.stack.clone();
        stack.push(unit.name.clone());
        let parent_rights = RightsSet::claimed_by(&unit.ir);
        let mut embedded: BTreeSet<String> = BTreeSet::new();
        for (name, via) in unit.child_names() {
            let path = if via == "delegation" {
                "delegation.targets"
            } else {
                "spawn.child_orchestrators"
            };
            if stack.contains(&name) {
                // A genuine cycle (`name` is an ancestor of this unit, not
                // just reachable through another branch): embedding it would
                // recurse forever, so unlike the diamond case below this is
                // fatal, not a note.
                diagnostics.push(unit.diagnostic(
                    &codes::CHILD_CYCLE,
                    path,
                    format!(
                        "`{name}` is already an ancestor of `{}` in the delegation graph",
                        unit.name
                    ),
                ));
                continue;
            }
            if !embedded.insert(name.clone()) {
                diagnostics.push(unit.diagnostic(
                    &codes::CHILD_REPEATED,
                    path,
                    format!("`{name}` is already embedded higher up in the delegation graph"),
                ));
                continue;
            }
            let child = match self.resolver.compile_child(&name, unit.depth + 1, &stack) {
                Ok(child) => child,
                Err(reason) => {
                    diagnostics.push(
                        Diagnostic::new(
                            &codes::UNKNOWN_CHILD,
                            format!("`{}` cannot embed `{name}`: {reason}", unit.name),
                        )
                        .with_path(path)
                        .with_span(unit.span_of_item(path, &name)),
                    );
                    continue;
                }
            };
            if !unit.ir.admits_child_binding(&name, &child.ir) {
                diagnostics.push(unit.diagnostic(
                    &codes::CHILD_EXCEEDS_PARENT,
                    path,
                    format!("child `{name}`: missing role grant or transitive delegation authority"),
                ));
            }
            let levels = family_levels(unit.depth, &child.children);
            for problem in child_problems(&unit.ir, &parent_rights, &child.ir, levels) {
                diagnostics.push(
                    Diagnostic::new(
                        &codes::CHILD_EXCEEDS_PARENT,
                        format!("child `{name}`: {problem}"),
                    )
                    .with_path(path)
                    .with_span(unit.span_of_item(path, &name)),
                );
            }
            // The family runs from one artifact on one target: the parent's
            // execution requirements cover every embedded child (PL-90;
            // union semantics: `ExecutionRequirements::union_child`). The
            // child's IR already carries its own children's requirements.
            unit.ir.requirements = unit.ir.requirements.union_child(&child.ir.requirements);
            let child_rights = RightsSet::claimed_by(&child.ir);
            // Every child runs the same executable, including in job mode.
            // Native linking must therefore include the whole family's tools.
            unit.features.extend(child.features);
            for entry in child.entries {
                if let Some(known) = unit.agents.iter().find(|known| known.id == entry.id) {
                    if known != &entry {
                        diagnostics.push(unit.diagnostic(
                            &codes::CHILD_EXCEEDS_PARENT,
                            path,
                            format!("conflicting transitive bindings for {}", entry.id),
                        ));
                    }
                } else {
                    unit.agents.push(entry);
                }
            }
            unit.children.push(CompiledChild {
                name: name.clone(),
                id: child.ir.id.to_string(),
                role: child.ir.role,
                parent: unit.name.clone(),
                via: via.to_owned(),
                depth: unit.depth + 1,
                read_only: !is_writing(&child_rights),
                snapshot: child.snapshot,
            });
            unit.children.extend(child.children);
        }
        diagnostics
    }
}

/// Levels of children the family of a direct child takes below a parent at
/// `unit_depth`: 1 for the child itself, more for its descendants `below`
/// (their depths are absolute, below the compiled root).
fn family_levels(unit_depth: u32, below: &[CompiledChild]) -> u32 {
    below
        .iter()
        .map(|child| child.depth.saturating_sub(unit_depth))
        .max()
        .unwrap_or(1)
        .max(1)
}

/// What a child claims beyond what the parent can pass down. `levels` is the
/// number of levels of children its embedded family takes below the parent
/// (1 for a child without children).
#[must_use]
pub fn child_problems(
    parent: &AgentIr,
    parent_rights: &RightsSet,
    child: &AgentIr,
    levels: u32,
) -> Vec<String> {
    let mut problems = Vec::new();
    if !parent.requirements.targets.is_empty()
        && !child.requirements.targets.is_empty()
        && !parent.requirements.targets.iter().any(|target| child.requirements.targets.contains(target))
    {
        problems.push("no common execution target".to_owned());
    }
    if !can_spawn(parent.role, child.role) {
        problems.push(format!(
            "role {:?} may not start role {:?}",
            parent.role, child.role
        ));
    }
    let child_rights = RightsSet::claimed_by(child);
    if let Some(parent_depth) = parent_rights.max_depth.filter(|depth| levels > *depth) {
        problems.push(if parent_depth == 0 {
            "the parent's max_depth 0 allows it no child".to_owned()
        } else {
            format!(
                "its family needs {levels} levels of children, but the parent's max_depth is {parent_depth}"
            )
        });
    }
    let tokens = parent_rights
        .budget_tokens
        .zip(child_rights.budget_tokens)
        .filter(|(parent_tokens, child_tokens)| child_tokens > parent_tokens);
    if let Some((parent_tokens, child_tokens)) = tokens {
        problems.push(format!(
            "max_tokens {child_tokens} exceeds the parent's {parent_tokens}"
        ));
    }
    let rank = |effort: harw_agent_dsl::ir_v2::Effort| {
        harw_agent_dsl::ir_v2::Effort::ALL
            .iter()
            .position(|candidate| *candidate == effort)
    };
    let effort = parent_rights
        .effort_cap
        .zip(child_rights.effort_cap)
        .filter(|(parent_effort, child_effort)| rank(*child_effort) > rank(*parent_effort));
    if let Some((parent_effort, child_effort)) = effort {
        problems.push(format!(
            "effort_cap {} exceeds the parent's {}",
            child_effort.as_str(),
            parent_effort.as_str()
        ));
    }
    let parent_caps: BTreeSet<&String> = parent.authority.capabilities.iter().collect();
    if !parent_caps.is_empty() {
        let extra: Vec<&str> = child
            .authority
            .capabilities
            .iter()
            .filter(|capability| !parent_caps.contains(capability))
            .map(String::as_str)
            .collect();
        if !extra.is_empty() {
            problems.push(format!(
                "authority capabilities the parent does not hold: {}",
                extra.join(", ")
            ));
        }
    }
    if let Some(selection) = &child.selection {
        let missing: Vec<&str> = selection
            .requires
            .iter()
            .filter(|tool| {
                !parent_rights.tools.contains(*tool) && !parent.spawn.pass_on_tools.contains(tool)
            })
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            problems.push(format!(
                "required tools the parent neither holds nor may pass on: {}",
                missing.join(", ")
            ));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use harw_agent_dsl::diagnostics::SourceFile;
    use harw_agent_dsl::ids::DefinitionId;
    use harw_agent_dsl::layers::DefinitionLayer;
    use harw_agent_dsl::{LowerSources, compile_agent};

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn ir(role: &str, body: &str) -> TestResult<AgentIr> {
        let files = [SourceFile::new(
            DefinitionLayer::UserGlobal,
            "agents/t/definition.toml",
            format!(
                "schema = \"harwness.agent/v1\"\nid = \"acme.agent.t@1\"\nversion = \"1.0.0\"\nrole = \"{role}\"\nspecialization = \"t\"\n\n{body}\n"
            ),
        )];
        compile_agent(
            &DefinitionId::parse("acme.agent.t@1")?,
            &LowerSources::new(&files),
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .map_err(|diagnostics| diagnostics.to_string().into())
    }

    fn problems(parent: &str, child: &str) -> TestResult<Vec<String>> {
        problems_at(parent, child, 1)
    }

    fn problems_at(parent: &str, child: &str, levels: u32) -> TestResult<Vec<String>> {
        let parent = ir("child-orchestrator", parent)?;
        let child = ir("worker", child)?;
        Ok(child_problems(
            &parent,
            &RightsSet::claimed_by(&parent),
            &child,
            levels,
        ))
    }

    fn below(depth: u32) -> CompiledChild {
        CompiledChild {
            name: "leaf".to_owned(),
            id: "acme.agent.leaf@1".to_owned(),
            role: harw_agent_dsl::roles::AgentRoleId::Worker,
            parent: "t".to_owned(),
            via: "delegation".to_owned(),
            depth,
            read_only: true,
            snapshot: String::new(),
        }
    }

    #[test]
    fn test_family_levels_counts_from_the_parent() {
        assert_eq!(family_levels(0, &[]), 1);
        assert_eq!(family_levels(1, &[below(3)]), 2);
    }

    #[test]
    fn test_depth_bounds_the_embedded_family_not_the_childs_statement() -> TestResult {
        let child = "[spawn]\nmax_depth = 9\n";
        assert_eq!(
            problems_at("[spawn]\nmax_depth = 0\n", child, 1)?,
            ["the parent's max_depth 0 allows it no child"]
        );
        assert!(problems_at("[spawn]\nmax_depth = 1\n", child, 1)?.is_empty());
        assert_eq!(
            problems_at("[spawn]\nmax_depth = 1\n", child, 2)?,
            ["its family needs 2 levels of children, but the parent's max_depth is 1"]
        );
        assert!(problems_at("[spawn]\nmax_depth = 2\n", child, 2)?.is_empty());
        Ok(())
    }

    const CHILD: &str = "[tools]\nadmitted = [\"fs.read\", \"shell.exec\", \"web.fetch\"]\n\n[selection]\nrequires = [\"fs.read\", \"shell.exec\"]\n";

    #[test]
    fn test_required_tool_the_parent_cannot_pass_on_is_a_problem() -> TestResult {
        let expected = "required tools the parent neither holds nor may pass on: shell.exec";
        for parent in [
            "[tools]\nadmitted = [\"fs.read\"]\n",
            // Forbidden for the parent itself and not on its list.
            "[tools]\nadmitted = [\"fs.read\"]\nforbidden = [\"shell.exec\"]\n",
        ] {
            assert_eq!(problems(parent, CHILD)?, [expected]);
        }
        Ok(())
    }

    #[test]
    fn test_required_tool_is_satisfied_by_admitted_or_pass_on_tools() -> TestResult {
        for parent in [
            "[tools]\nadmitted = [\"fs.read\", \"shell.exec\"]\n",
            "[tools]\nadmitted = [\"fs.read\"]\nforbidden = [\"shell.exec\"]\n\n[delegation]\npass_on_tools = [\"shell.exec\"]\n",
        ] {
            assert!(problems(parent, CHILD)?.is_empty(), "{parent}");
        }
        Ok(())
    }

    #[test]
    fn assigned_orchestrator_needs_exact_grant_and_bounded_pass_on() -> TestResult {
        let mut parent = ir("child-orchestrator", "[delegation]\ntargets = ['lead']")?;
        let mut child = ir("child-orchestrator", "")?;
        assert!(!parent.admits_child_binding("lead", &child));
        parent.spawn.child_orchestrators.push("*".into());
        assert!(!parent.admits_child_binding("lead", &child));
        parent.spawn.child_orchestrators = vec!["lead".into()];
        assert!(parent.admits_child_binding("lead", &child));
        child.spawn.pass_on_tools.push("fs.write".into());
        assert!(!parent.admits_child_binding("lead", &child));
        parent.permissions.tools.push("fs.write".into());
        assert!(!parent.admits_child_binding("lead", &child));
        parent.permissions.tools.clear();
        parent.spawn.pass_on_tools.push("fs.write".into());
        assert!(parent.admits_child_binding("lead", &child));
        assert!(parent.permissions.tools.is_empty());
        assert!(!parent.admits_child_binding("another", &child));
        Ok(())
    }

    #[test]
    fn required_handoff_must_have_a_named_direct_edge() -> TestResult {
        let mut parent = ir("root-orchestrator",
            "[tools]\nadmitted = ['transfer_to_worker']\n[selection]\nrequires = ['transfer_to_worker']")?;
        let id = parent.id.to_string();
        assert!(!parent.has_valid_binding(&id));
        parent.spawn.child_orchestrators.push("*".into());
        assert!(!parent.has_valid_binding(&id));
        parent.spawn.delegation_targets = Some(vec!["other".into()]);
        assert!(!parent.has_valid_binding(&id));
        parent.spawn.delegation_targets = Some(vec!["worker".into()]);
        assert!(parent.has_valid_binding(&id));
        Ok(())
    }

    #[test]
    fn final_binding_rejects_rehashed_version_and_pruned_requirement() -> TestResult {
        let mut worker = ir("worker", CHILD)?;
        let id = worker.id.to_string();
        assert!(worker.has_valid_binding(&id));
        assert!(!worker.has_valid_binding("other.agent.t@1"));
        worker.version.0.major += 1;
        worker = worker.with_snapshot();
        assert!(!worker.has_valid_binding(&id));
        worker.version.0.major -= 1;
        worker.permissions.tools.retain(|name| name != "shell.exec");
        worker = worker.with_snapshot();
        assert!(!worker.has_valid_binding(&id));
        Ok(())
    }

    #[test]
    fn test_tools_without_a_requirement_are_not_compared() -> TestResult {
        let child = "[tools]\nadmitted = [\"shell.exec\"]\n";
        assert!(problems("", child)?.is_empty());
        assert!(problems("", &format!("{child}\n[selection]\ngeneric = true\n"))?.is_empty());
        Ok(())
    }
}
