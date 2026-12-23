//! Rights algebra of the compiler: what a manifest claims, what its base
//! role allows, and the author ceiling.
//!
//! This mirrors `claimed_rights_of`/`base_role_rights_of` in
//! `harw_registry_defaults::agent_definition_tools` and the base-role
//! selection of `harw_registry_defaults::roster` (`ceiling_for`), over
//! [`AgentIr`] instead of the legacy view, with one deliberate difference:
//! a base role that makes *no statement* about depth or budget (`None`)
//! bounds nothing there (the runtime default applies), where the steward's
//! proposal check treats it as zero to force a human review.

use std::collections::{BTreeMap, BTreeSet};

use harw_agent_dsl::ir_v2::{ANY_CHILD_ORCHESTRATOR, AgentIr, Effort};
use harw_agent_dsl::roles::AgentRoleId;
use serde::Serialize;

use crate::builtins::{RoleDefaults, builtin_defaults, require_builtin_defaults};
use crate::error::CompileError;

/// A set of rights in one comparable shape.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RightsSet {
    /// Admitted tools.
    pub tools: BTreeSet<String>,
    /// Capability classes of the tools (catalog labels).
    pub classes: BTreeSet<String>,
    /// Maximum spawn depth; `None`: no statement.
    pub max_depth: Option<u32>,
    /// Token budget; `None`: no statement.
    pub budget_tokens: Option<u64>,
    /// Effort cap; `None`: no statement.
    pub effort_cap: Option<Effort>,
    /// Tools it may pass on to its children without holding them. They are
    /// not its own calls, so neither [`Self::tools`] nor [`Self::classes`]
    /// covers them.
    pub pass_on_tools: BTreeSet<String>,
    /// Child orchestrators it may start: exact names, or
    /// [`ANY_CHILD_ORCHESTRATOR`] for every one.
    pub child_orchestrators: BTreeSet<String>,
}

impl RightsSet {
    /// The rights an IR claims: its effective tools (admitted minus
    /// forbidden), their catalog classes, `spawn.max_depth`,
    /// `spawn.budget.max_tokens`, `spawn.budget.effort_cap`,
    /// `spawn.pass_on_tools` and `spawn.child_orchestrators`.
    ///
    /// # Description
    /// A user-interface agent that does not state its child orchestrators
    /// (`spawn.child_orchestrators_stated == false`) claims none here; like
    /// `max_depth: None` the runtime default applies.
    #[must_use]
    pub fn claimed_by(ir: &AgentIr) -> Self {
        let tools: BTreeSet<String> = ir
            .tools
            .admitted
            .iter()
            .filter(|tool| !ir.tools.forbidden.contains(tool))
            .cloned()
            .collect();
        let budget = ir.spawn.budget.as_ref();
        Self {
            classes: classes_of(&tools),
            tools,
            max_depth: ir.spawn.max_depth,
            budget_tokens: budget.and_then(|budget| budget.max_tokens),
            effort_cap: budget.and_then(|budget| budget.effort_cap),
            pass_on_tools: ir.spawn.pass_on_tools.iter().cloned().collect(),
            child_orchestrators: ir.spawn.child_orchestrators.iter().cloned().collect(),
        }
    }

    /// An author ceiling from explicit tools (classes derived), depth,
    /// budget and effort.
    ///
    /// # Description
    /// It grants no pass-on tools beyond `tools` and no child orchestrators
    /// (fail closed); a caller that grants some sets
    /// [`Self::pass_on_tools`] and [`Self::child_orchestrators`].
    #[must_use]
    pub fn ceiling(
        tools: impl IntoIterator<Item = String>,
        max_depth: Option<u32>,
        budget_tokens: Option<u64>,
        effort_cap: Option<Effort>,
    ) -> Self {
        let tools: BTreeSet<String> = tools.into_iter().collect();
        Self {
            classes: classes_of(&tools),
            tools,
            max_depth,
            budget_tokens,
            effort_cap,
            pass_on_tools: BTreeSet::new(),
            child_orchestrators: BTreeSet::new(),
        }
    }
}

/// Catalog class labels of `tools` (unknown tools contribute nothing).
#[must_use]
pub fn classes_of(tools: &BTreeSet<String>) -> BTreeSet<String> {
    let defaults = builtin_defaults();
    tools
        .iter()
        .filter_map(|tool| defaults.capability(tool))
        .map(|capability| capability.class.to_owned())
        .collect()
}

/// `true` if any tool of the set writes, runs processes or acts on the host
/// (the catalog's writing classes).
#[must_use]
pub fn is_writing(rights: &RightsSet) -> bool {
    builtin_defaults()
        .writing_classes()
        .iter()
        .any(|class| rights.classes.contains(*class))
}

/// What a claim adds over a limit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RightsDelta {
    /// Tools the limit does not admit.
    pub added_tools: Vec<String>,
    /// Classes the limit does not hold.
    pub added_classes: Vec<String>,
    /// Pass-on tools the limit neither holds nor may pass on.
    pub added_pass_on_tools: Vec<String>,
    /// Child orchestrators the limit does not grant, by name or
    /// [`ANY_CHILD_ORCHESTRATOR`].
    pub added_child_orchestrators: Vec<String>,
    /// Depth above the limit: `(claimed, limit)`.
    pub depth: Option<(u32, u32)>,
    /// Budget above the limit: `(claimed, limit)`.
    pub budget: Option<(u64, u64)>,
    /// Effort above the limit: `(claimed, limit)`.
    pub effort: Option<(Effort, Effort)>,
}

impl RightsDelta {
    /// `true` without any widening.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added_tools.is_empty()
            && self.added_classes.is_empty()
            && self.added_pass_on_tools.is_empty()
            && self.added_child_orchestrators.is_empty()
            && self.depth.is_none()
            && self.budget.is_none()
            && self.effort.is_none()
    }

    /// One line per widening (`tools: shell.exec`, `depth: 3 > 1`, …).
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if !self.added_tools.is_empty() {
            lines.push(format!("tools: {}", self.added_tools.join(", ")));
        }
        if !self.added_classes.is_empty() {
            lines.push(format!("classes: {}", self.added_classes.join(", ")));
        }
        if !self.added_pass_on_tools.is_empty() {
            lines.push(format!(
                "pass_on_tools: {}",
                self.added_pass_on_tools.join(", ")
            ));
        }
        if !self.added_child_orchestrators.is_empty() {
            lines.push(format!(
                "child_orchestrators: {}",
                self.added_child_orchestrators.join(", ")
            ));
        }
        if let Some((claimed, limit)) = self.depth {
            lines.push(format!("max_depth: {claimed} > {limit}"));
        }
        if let Some((claimed, limit)) = self.budget {
            lines.push(format!("max_tokens: {claimed} > {limit}"));
        }
        if let Some((claimed, limit)) = self.effort {
            lines.push(format!(
                "effort_cap: {} > {}",
                claimed.as_str(),
                limit.as_str()
            ));
        }
        lines
    }
}

fn effort_rank(effort: Effort) -> usize {
    Effort::ALL
        .iter()
        .position(|candidate| *candidate == effort)
        .unwrap_or(Effort::ALL.len())
}

/// The pass-on tools of `claimed` that `limit` neither holds nor may pass on.
///
/// # Description
/// The rule of the runtime clamp (`AgentIr::clamped_to`): what the limit
/// holds itself it may also pass on. Handoff tools are not exempt.
fn added_pass_on_tools(claimed: &RightsSet, limit: &RightsSet) -> Vec<String> {
    claimed
        .pass_on_tools
        .iter()
        .filter(|tool| !limit.tools.contains(*tool) && !limit.pass_on_tools.contains(*tool))
        .cloned()
        .collect()
}

/// The child orchestrators of `claimed` that `limit` does not grant.
fn added_child_orchestrators(claimed: &RightsSet, limit: &RightsSet) -> Vec<String> {
    if limit.child_orchestrators.contains(ANY_CHILD_ORCHESTRATOR) {
        return Vec::new();
    }
    claimed
        .child_orchestrators
        .difference(&limit.child_orchestrators)
        .cloned()
        .collect()
}

/// Compares `claimed` against `limit`.
///
/// # Description
/// Tools: set difference, except handoff tools (`transfer_to_*`) whose
/// target is in `handoff_targets` (delegation grants are checked by the
/// delegation rules, not by the tool ceiling). Classes: set difference.
/// Pass-on tools: those the limit neither holds nor may pass on. Child
/// orchestrators: set difference, except that [`ANY_CHILD_ORCHESTRATOR`] in
/// the limit admits everything; claimed against a list without it, the
/// wildcard is itself an addition, whatever the list names.
/// Depth, budget and effort: only where the limit makes a statement.
#[must_use]
pub fn delta(
    claimed: &RightsSet,
    limit: &RightsSet,
    handoff_targets: &BTreeSet<String>,
) -> RightsDelta {
    let added_tools: Vec<String> = claimed
        .tools
        .difference(&limit.tools)
        .filter(|tool| {
            tool.strip_prefix("transfer_to_")
                .is_none_or(|target| !handoff_targets.contains(target))
        })
        .cloned()
        .collect();
    let added_classes: Vec<String> = claimed
        .classes
        .difference(&limit.classes)
        .filter(|class| {
            // A class that only enters through exempted handoff tools is
            // not a widening either.
            claimed.tools.iter().any(|tool| {
                added_tools.contains(tool)
                    && builtin_defaults()
                        .capability(tool)
                        .is_some_and(|capability| capability.class == class.as_str())
            })
        })
        .cloned()
        .collect();
    let depth = match (claimed.max_depth, limit.max_depth) {
        (Some(claimed), Some(limit)) if claimed > limit => Some((claimed, limit)),
        _ => None,
    };
    let budget = match (claimed.budget_tokens, limit.budget_tokens) {
        (Some(claimed), Some(limit)) if claimed > limit => Some((claimed, limit)),
        _ => None,
    };
    let effort = match (claimed.effort_cap, limit.effort_cap) {
        (Some(claimed), Some(limit)) if effort_rank(claimed) > effort_rank(limit) => {
            Some((claimed, limit))
        }
        _ => None,
    };
    RightsDelta {
        added_tools,
        added_classes,
        added_pass_on_tools: added_pass_on_tools(claimed, limit),
        added_child_orchestrators: added_child_orchestrators(claimed, limit),
        depth,
        budget,
        effort,
    }
}

/// The built-in role a definition is bounded by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BaseCeiling {
    /// The built-in role name whose rights bound the definition.
    pub base_role: String,
    /// Why this role: `self` (the definition is that role), `extends`
    /// (a built-in role in its `extends` chain) or `generic` (only a base
    /// layer, or none, in the chain).
    pub reason: String,
    /// The ceiling.
    pub rights: RightsSet,
    /// Tools in `rights.tools` that the definition may hold but not pass on,
    /// because the base role itself does not hold them.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub hold_only_tools: BTreeSet<String>,
}

impl BaseCeiling {
    /// The pass-on tools of `claimed` that this ceiling does not allow.
    ///
    /// # Description
    /// As the runtime clamp (`AgentIr::clamped_to_with_pass_on`): what the
    /// base role may pass on or holds itself is allowed, what the definition
    /// may only hold ([`Self::hold_only_tools`]) is not.
    pub(crate) fn added_pass_on_tools(&self, claimed: &RightsSet) -> Vec<String> {
        claimed
            .pass_on_tools
            .iter()
            .filter(|tool| {
                let held =
                    self.rights.tools.contains(*tool) && !self.hold_only_tools.contains(*tool);
                !held && !self.rights.pass_on_tools.contains(*tool)
            })
            .cloned()
            .collect()
    }
}

/// The lowered built-in roles and bases, loaded once per compiler.
#[derive(Debug, Clone)]
pub struct BuiltinCeilings {
    roles: BTreeMap<String, AgentIr>,
    bases: BTreeMap<String, AgentIr>,
    names: RoleDefaults,
    catalog_tools: Vec<&'static str>,
}

impl BuiltinCeilings {
    /// Lowers the built-in roles and bases.
    ///
    /// # Errors
    /// [`CompileError::Other`] if a built-in definition is broken (a build
    /// defect) or no [`crate::builtins::BuiltinDefaults`] are installed.
    pub fn load(now: time::OffsetDateTime) -> Result<Self, CompileError> {
        let defaults = require_builtin_defaults()?;
        let roles = defaults
            .agent_irs(now)
            .map_err(|error| CompileError::Other(format!("built-in roles: {error}")))?;
        let bases = defaults
            .base_irs(now)
            .map_err(|error| CompileError::Other(format!("built-in bases: {error}")))?;
        Ok(Self {
            roles: roles.into_iter().collect(),
            bases: bases.into_iter().collect(),
            names: defaults.roles(),
            catalog_tools: defaults.catalog_tools(),
        })
    }

    /// Ceilings from explicit roles, without bases and generic names. The
    /// unit tests of this crate cannot install the real built-in defaults.
    #[cfg(test)]
    pub(crate) fn from_parts(
        roles: BTreeMap<String, AgentIr>,
        catalog_tools: Vec<&'static str>,
    ) -> Self {
        Self {
            roles,
            bases: BTreeMap::new(),
            names: RoleDefaults::EMPTY,
            catalog_tools,
        }
    }

    /// The lowered built-in role `name`.
    #[must_use]
    pub fn role(&self, name: &str) -> Option<&AgentIr> {
        self.roles.get(name)
    }

    /// Built-in role names, sorted.
    pub fn role_names(&self) -> impl Iterator<Item = &str> {
        self.roles.keys().map(String::as_str)
    }

    fn role_by_id(&self, id: &str) -> Option<(&str, &AgentIr)> {
        self.roles
            .iter()
            .find(|(_, ir)| ir.id.to_string() == id)
            .map(|(name, ir)| (name.as_str(), ir))
    }

    fn base_by_id(&self, id: &str) -> Option<&str> {
        self.bases
            .iter()
            .find(|(_, ir)| ir.id.to_string() == id)
            .map(|(name, _)| name.as_str())
    }

    /// The base-role ceiling of `ir` (see `roster::ceiling_for`).
    ///
    /// # Description
    /// 1. `ir` *is* a built-in role (same ID): its own lowered rights.
    /// 2. The nearest `extends` step that names a built-in role of the same
    ///    organizational role: that role's rights.
    /// 3. Otherwise the generic ceiling of the role: a worker is bounded by
    ///    `analyst` (plus `fs.write`/`fs.edit`, to hold but not to pass on,
    ///    if it admits one of them; depth at most 1; the one test-engineer
    ///    definition may also hold, not pass on, its extra tools while such
    ///    a write tool is in effect), a UIA worker by
    ///    `uia-explorer`, a child orchestrator by `child-orchestrator-base`
    ///    plus the tools a generic one may state in
    ///    `delegation.pass_on_tools`, a root orchestrator by the built-in
    ///    root role. The last holds over no built-in ancestor, over any base
    ///    layer and over a built-in child orchestrator.
    ///
    /// `None` if the nearest built-in ancestor belongs to another role (a
    /// root orchestrator over a worker role, a worker over
    /// `child-orchestrator-base`) and for the steward.
    #[must_use]
    pub fn ceiling_for(&self, ir: &AgentIr) -> Option<BaseCeiling> {
        let id = ir.id.to_string();
        if let Some((name, own)) = self.role_by_id(&id) {
            return Some(BaseCeiling {
                base_role: name.to_owned(),
                reason: "self".to_owned(),
                rights: RightsSet::claimed_by(own),
                hold_only_tools: BTreeSet::new(),
            });
        }
        let ancestor = ir
            .trace
            .steps
            .iter()
            .rev()
            .filter(|step| step.kind == "base" && step.source != id)
            .find_map(|step| {
                self.role_by_id(&step.source)
                    .map(|(name, role_ir)| Ancestor::Role(name, role_ir))
                    .or_else(|| self.base_by_id(&step.source).map(Ancestor::Base))
            });
        match ancestor {
            Some(Ancestor::Role(name, role_ir)) if role_ir.role == ir.role => Some(BaseCeiling {
                base_role: name.to_owned(),
                reason: "extends".to_owned(),
                rights: RightsSet::claimed_by(role_ir),
                hold_only_tools: BTreeSet::new(),
            }),
            Some(Ancestor::Role(_, role_ir))
                if ir.role == AgentRoleId::RootOrchestrator
                    && role_ir.role == AgentRoleId::ChildOrchestrator =>
            {
                self.generic(ir)
            }
            Some(Ancestor::Role(..)) => None,
            Some(Ancestor::Base(base)) => {
                let child_orchestrator_base = base == self.names.child_orchestrator_base_name
                    && ir.role == AgentRoleId::ChildOrchestrator;
                if child_orchestrator_base
                    || base == self.names.worker_base_name
                    || ir.role == AgentRoleId::RootOrchestrator
                {
                    self.generic(ir)
                } else {
                    None
                }
            }
            None => self.generic(ir),
        }
    }

    fn generic(&self, ir: &AgentIr) -> Option<BaseCeiling> {
        let RoleDefaults {
            child_orchestrator_base_name,
            generic_worker_base,
            generic_worker_max_depth,
            generic_child_orchestrator_base,
            generic_uia_worker_base,
            generic_worker_write_tools,
            generic_root_orchestrator_base,
            generic_orchestrator_pass_on_tools,
            test_engineer_definition_id,
            test_engineer_extra_tools,
            ..
        } = self.names;
        match ir.role {
            AgentRoleId::Worker => {
                let base = self.roles.get(generic_worker_base)?;
                let mut rights = RightsSet::claimed_by(base);
                let writes = ir
                    .tools
                    .admitted
                    .iter()
                    .any(|tool| generic_worker_write_tools.contains(&tool.as_str()));
                let mut hold_only_tools = BTreeSet::new();
                if writes {
                    hold_only_tools = generic_worker_write_tools
                        .iter()
                        .filter(|tool| !rights.tools.contains(**tool))
                        .map(|tool| (*tool).to_owned())
                        .collect();
                    rights.tools.extend(
                        generic_worker_write_tools
                            .iter()
                            .map(|tool| (*tool).to_owned()),
                    );
                    rights.classes = classes_of(&rights.tools);
                }
                // As in the roster: one definition keeps its extra tools, and
                // only while a write tool is really in effect.
                let test_engineer = writes
                    && ir.id.to_string() == test_engineer_definition_id
                    && ir.tools.admitted.iter().any(|tool| {
                        generic_worker_write_tools.contains(&tool.as_str())
                            && !ir.tools.forbidden.contains(tool)
                    });
                if test_engineer {
                    for tool in test_engineer_extra_tools {
                        if !rights.tools.contains(*tool) {
                            hold_only_tools.insert((*tool).to_owned());
                        }
                        rights.tools.insert((*tool).to_owned());
                    }
                    rights.classes = classes_of(&rights.tools);
                }
                rights.max_depth =
                    Some(rights.max_depth.map_or(generic_worker_max_depth, |depth| {
                        depth.min(generic_worker_max_depth)
                    }));
                Some(BaseCeiling {
                    base_role: generic_worker_base.to_owned(),
                    reason: if writes {
                        "generic writing worker".to_owned()
                    } else {
                        "generic worker".to_owned()
                    },
                    rights,
                    hold_only_tools,
                })
            }
            AgentRoleId::UiaWorker => {
                let base = self.roles.get(generic_uia_worker_base)?;
                Some(BaseCeiling {
                    base_role: generic_uia_worker_base.to_owned(),
                    reason: "generic UIA worker".to_owned(),
                    rights: RightsSet::claimed_by(base),
                    hold_only_tools: BTreeSet::new(),
                })
            }
            AgentRoleId::ChildOrchestrator => {
                let base = self.bases.get(child_orchestrator_base_name)?;
                let mut rights = RightsSet::claimed_by(base);
                rights.pass_on_tools.extend(
                    generic_orchestrator_pass_on_tools
                        .iter()
                        .map(|tool| (*tool).to_owned()),
                );
                Some(BaseCeiling {
                    base_role: generic_child_orchestrator_base.to_owned(),
                    reason: "generic child orchestrator".to_owned(),
                    rights,
                    hold_only_tools: BTreeSet::new(),
                })
            }
            AgentRoleId::RootOrchestrator => {
                let base = self.roles.get(generic_root_orchestrator_base)?;
                Some(BaseCeiling {
                    base_role: generic_root_orchestrator_base.to_owned(),
                    reason: "generic root orchestrator".to_owned(),
                    rights: RightsSet::claimed_by(base),
                    hold_only_tools: BTreeSet::new(),
                })
            }
            AgentRoleId::UserInterface => {
                let mut rights = RightsSet::ceiling(
                    self.catalog_tools.iter().map(|tool| (*tool).to_owned()),
                    None,
                    None,
                    None,
                );
                // The role may name any child orchestrator or all of them.
                rights
                    .child_orchestrators
                    .insert(ANY_CHILD_ORCHESTRATOR.to_owned());
                Some(BaseCeiling {
                    base_role: USER_INTERFACE_BASE.to_owned(),
                    reason: "the user's own agent: every catalog tool, runtime flags narrow"
                        .to_owned(),
                    rights,
                    hold_only_tools: BTreeSet::new(),
                })
            }
            _ => None,
        }
    }
}

/// Base-role label of a user-interface agent (the UIA has no built-in role
/// row; it runs with the user's rights, narrowed at runtime).
pub const USER_INTERFACE_BASE: &str = "user-interface";

enum Ancestor<'a> {
    Role(&'a str, &'a AgentIr),
    Base(&'a str),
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

    fn names(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    /// The orchestrators `claimed` adds over `limit`.
    fn added_orchestrators(claimed: &[&str], limit: &[&str]) -> Vec<String> {
        let rights = |items: &[&str]| RightsSet {
            child_orchestrators: names(items),
            ..RightsSet::default()
        };
        delta(&rights(claimed), &rights(limit), &BTreeSet::new()).added_child_orchestrators
    }

    fn set(tools: &[&str], depth: Option<u32>, budget: Option<u64>) -> RightsSet {
        RightsSet::ceiling(
            tools.iter().map(|tool| (*tool).to_owned()),
            depth,
            budget,
            None,
        )
    }

    #[test]
    fn test_no_statement_in_the_limit_bounds_nothing() {
        let claimed = set(&["fs.read"], Some(5), Some(1_000_000));
        let limit = set(&["fs.read"], None, None);
        assert!(delta(&claimed, &limit, &BTreeSet::new()).is_empty());
    }

    #[test]
    fn test_claimed_rights_carry_pass_on_tools_and_child_orchestrators() -> TestResult {
        let own = "[tools]\nadmitted = [\"fs.read\"]\n";
        let ir = ir(
            "child-orchestrator",
            &format!(
                "{own}\n[delegation]\npass_on_tools = [\"shell.exec\"]\n\n[spawn]\nchild_orchestrators = [\"coding\"]\n"
            ),
        )?;
        let claimed = RightsSet::claimed_by(&ir);
        assert_eq!(claimed.pass_on_tools, names(&["shell.exec"]));
        assert_eq!(claimed.child_orchestrators, names(&["coding"]));
        assert_eq!(claimed.tools, names(&["fs.read"]));
        assert_eq!(claimed.classes, classes_of(&names(&["fs.read"])));
        Ok(())
    }

    #[test]
    fn test_pass_on_tools_are_bounded_by_held_and_pass_on_tools_of_the_limit() {
        let mut claimed = set(&[], None, None);
        claimed.pass_on_tools = names(&["fs.read", "shell.exec", "web.fetch"]);
        let mut limit = set(&["fs.read"], None, None);
        limit.pass_on_tools = names(&["web.fetch"]);
        let delta = delta(&claimed, &limit, &BTreeSet::new());
        assert_eq!(delta.added_pass_on_tools, ["shell.exec"]);
        assert!(delta.added_tools.is_empty());
        assert!(!delta.is_empty());
        assert_eq!(delta.lines(), ["pass_on_tools: shell.exec"]);
    }

    #[test]
    fn test_the_wildcard_counts_as_more_than_any_list_of_child_orchestrators() {
        assert_eq!(
            added_orchestrators(&["coding", "research"], &["coding"]),
            ["research"]
        );
        assert_eq!(added_orchestrators(&["*"], &["coding", "research"]), ["*"]);
        assert!(added_orchestrators(&["coding"], &["*"]).is_empty());
        assert!(added_orchestrators(&["*"], &["*"]).is_empty());
        assert_eq!(
            added_orchestrators(&["coding", "research"], &[]),
            ["coding", "research"]
        );
    }

    #[test]
    fn test_added_child_orchestrators_are_a_named_widening() {
        let mut claimed = set(&["fs.read"], None, None);
        claimed.child_orchestrators = names(&["*", "coding"]);
        let limit = set(&["fs.read"], None, None);
        let delta = delta(&claimed, &limit, &BTreeSet::new());
        assert!(!delta.is_empty());
        assert_eq!(delta.lines(), ["child_orchestrators: *, coding"]);
    }

    #[test]
    fn test_the_user_interface_ceiling_admits_every_child_orchestrator() -> TestResult {
        let ceilings = BuiltinCeilings::from_parts(BTreeMap::new(), vec!["fs.read"]);
        let uia = ir(
            "user-interface",
            "[delegation]\npass_on_tools = [\"fs.read\"]\n\n[spawn]\nchild_orchestrators = [\"coding\"]\n",
        )?;
        let base = ceilings.ceiling_for(&uia).ok_or("no ceiling")?;
        assert_eq!(base.base_role, USER_INTERFACE_BASE);
        let claimed = RightsSet::claimed_by(&uia);
        assert!(delta(&claimed, &base.rights, &BTreeSet::new()).is_empty());
        Ok(())
    }

    const NAMES: RoleDefaults = RoleDefaults {
        worker_base_name: "worker-base",
        child_orchestrator_base_name: "child-base",
        generic_worker_base: "analyst",
        generic_worker_max_depth: 1,
        // The same label as the built-in role `lead`, as in the real defaults.
        generic_child_orchestrator_base: "lead",
        generic_worker_write_tools: &["fs.write", "fs.edit"],
        generic_root_orchestrator_base: "root",
        generic_orchestrator_pass_on_tools: &["fs.write"],
        test_engineer_definition_id: "acme.agent.engineer@1",
        test_engineer_extra_tools: &["cargo.test_one"],
        ..RoleDefaults::EMPTY
    };

    /// `(name, role, base layer, body)` of the synthetic built-in definitions.
    const BUILT_IN: &[(&str, &str, bool, &str)] = &[
        ("worker-base", "worker", true, ""),
        (
            "child-base",
            "child-orchestrator",
            true,
            "[tools]\nadmitted = [\"fs.read\"]\n",
        ),
        (
            "analyst",
            "worker",
            false,
            "[tools]\nadmitted = [\"fs.read\"]\n",
        ),
        (
            "lead",
            "child-orchestrator",
            false,
            "[tools]\nadmitted = [\"fs.read\"]\n\n[delegation]\npass_on_tools = [\"web.fetch\"]\n",
        ),
        (
            "root",
            "root-orchestrator",
            false,
            "[tools]\nadmitted = [\"fs.read\"]\n\n[delegation]\npass_on_tools = [\"web.search\"]\n",
        ),
        (
            "game",
            "root-orchestrator",
            false,
            "[tools]\nadmitted = [\"fs.read\"]\n",
        ),
    ];

    /// What a definition that extends the built-in `extends` claims, and its
    /// ceiling.
    fn over(
        role: &str,
        extends: Option<&str>,
        body: &str,
    ) -> TestResult<(RightsSet, Option<BaseCeiling>)> {
        over_named("t", role, extends, body)
    }

    /// [`over`] for a definition with the ID `acme.agent.<own_name>@1`.
    fn over_named(
        own_name: &str,
        role: &str,
        extends: Option<&str>,
        body: &str,
    ) -> TestResult<(RightsSet, Option<BaseCeiling>)> {
        let source = |layer: DefinitionLayer, name: &str, role: &str, body: &str| {
            SourceFile::new(
                layer,
                format!("agents/{name}/definition.toml"),
                format!(
                    "schema = \"harwness.agent/v1\"\nid = \"acme.agent.{name}@1\"\nversion = \"1.0.0\"\nrole = \"{role}\"\nspecialization = \"{name}\"\n{body}\n"
                ),
            )
        };
        let mut files: Vec<SourceFile> = BUILT_IN
            .iter()
            .map(|(name, role, _, body)| source(DefinitionLayer::BuiltIn, name, role, body))
            .collect();
        let extends = extends.map_or_else(String::new, |base| {
            format!("extends = {{ id = \"acme.agent.{base}@1\" }}\n")
        });
        files.push(source(
            DefinitionLayer::UserGlobal,
            own_name,
            role,
            &format!("{extends}\n{body}"),
        ));
        let lower = |name: &str| -> TestResult<AgentIr> {
            compile_agent(
                &DefinitionId::parse(&format!("acme.agent.{name}@1"))?,
                &LowerSources::new(&files),
                time::OffsetDateTime::UNIX_EPOCH,
            )
            .map_err(|diagnostics| diagnostics.to_string().into())
        };
        let mut ceilings = BuiltinCeilings {
            roles: BTreeMap::new(),
            bases: BTreeMap::new(),
            names: NAMES,
            catalog_tools: Vec::new(),
        };
        for (name, _, base_layer, _) in BUILT_IN {
            let known = if *base_layer {
                &mut ceilings.bases
            } else {
                &mut ceilings.roles
            };
            known.insert((*name).to_owned(), lower(name)?);
        }
        let own = lower(own_name)?;
        Ok((RightsSet::claimed_by(&own), ceilings.ceiling_for(&own)))
    }

    #[test]
    fn test_a_generic_child_orchestrator_may_state_the_extra_pass_on_tools() -> TestResult {
        let body = "[delegation]\npass_on_tools = [\"fs.read\", \"fs.write\", \"shell.exec\"]\n";
        for extends in [Some("child-base"), None] {
            let (claimed, base) = over("child-orchestrator", extends, body)?;
            let base = base.ok_or("no ceiling")?;
            assert_eq!(base.reason, "generic child orchestrator");
            assert_eq!(base.added_pass_on_tools(&claimed), ["shell.exec"]);
            assert!(!base.rights.tools.contains("fs.write"), "a limit, no grant");
        }
        Ok(())
    }

    #[test]
    fn test_a_built_in_child_orchestrator_bounds_by_its_own_list_only() -> TestResult {
        let (claimed, base) = over(
            "child-orchestrator",
            Some("lead"),
            "[delegation]\npass_on_tools = [\"fs.write\", \"web.fetch\"]\n",
        )?;
        let base = base.ok_or("no ceiling")?;
        // The generic ceiling carries the same label.
        assert_eq!(base.base_role, NAMES.generic_child_orchestrator_base);
        assert_eq!(base.reason, "extends");
        assert_eq!(base.added_pass_on_tools(&claimed), ["fs.write"]);
        Ok(())
    }

    #[test]
    fn test_a_root_orchestrator_is_bounded_by_the_built_in_root() -> TestResult {
        for extends in [None, Some("child-base"), Some("worker-base"), Some("lead")] {
            let (_, base) = over("root-orchestrator", extends, "")?;
            let base = base.ok_or_else(|| format!("no ceiling over {extends:?}"))?;
            assert_eq!(base.base_role, "root", "{extends:?}");
            assert_eq!(base.reason, "generic root orchestrator", "{extends:?}");
            // The extension of a generic child orchestrator does not apply.
            assert_eq!(base.rights.pass_on_tools, names(&["web.search"]));
        }
        let (_, base) = over("root-orchestrator", Some("game"), "")?;
        let base = base.ok_or("no ceiling")?;
        assert_eq!(
            (base.base_role.as_str(), base.reason.as_str()),
            ("game", "extends")
        );
        Ok(())
    }

    #[test]
    fn test_another_organizational_role_has_no_ceiling() -> TestResult {
        for (role, extends) in [
            ("root-orchestrator", "analyst"),
            ("child-orchestrator", "analyst"),
            ("worker", "child-base"),
            ("worker", "lead"),
        ] {
            let (_, base) = over(role, Some(extends), "")?;
            assert!(base.is_none(), "{role} over {extends}");
        }
        Ok(())
    }

    #[test]
    fn test_a_generic_writing_worker_holds_the_write_tools_but_cannot_pass_them_on() -> TestResult {
        let (claimed, base) = over(
            "worker",
            Some("worker-base"),
            "[tools]\nadmitted = [\"fs.read\", \"fs.write\"]\n\n[delegation]\npass_on_tools = [\"fs.read\", \"fs.write\"]\n",
        )?;
        let base = base.ok_or("no ceiling")?;
        assert_eq!(base.reason, "generic writing worker");
        assert_eq!(base.hold_only_tools, names(&["fs.edit", "fs.write"]));
        let over_base = delta(&claimed, &base.rights, &BTreeSet::new());
        assert!(over_base.added_tools.is_empty());
        assert_eq!(base.added_pass_on_tools(&claimed), ["fs.write"]);

        let (_, reader) = over(
            "worker",
            Some("worker-base"),
            "[tools]\nadmitted = [\"fs.read\"]\n",
        )?;
        let shown = serde_json::to_value(reader.ok_or("no ceiling")?)?;
        assert!(shown.get("hold_only_tools").is_none(), "{shown}");
        Ok(())
    }

    #[test]
    fn test_only_the_test_engineer_definition_holds_its_extra_tools() -> TestResult {
        const BODY: &str = "[tools]\nadmitted = [\"fs.read\", \"fs.write\", \"cargo.test_one\", \"shell.exec\"]\n\n[delegation]\npass_on_tools = [\"cargo.test_one\"]\n";

        let (claimed, base) = over_named("engineer", "worker", Some("worker-base"), BODY)?;
        let base = base.ok_or("no ceiling")?;
        assert!(base.hold_only_tools.contains("cargo.test_one"));
        let over_base = delta(&claimed, &base.rights, &BTreeSet::new());
        assert_eq!(over_base.added_tools, ["shell.exec"]);
        assert_eq!(base.added_pass_on_tools(&claimed), ["cargo.test_one"]);

        // Another ID, or no write tool: no exception.
        for (name, body) in [
            ("t", BODY),
            (
                "engineer",
                "[tools]\nadmitted = [\"fs.read\", \"cargo.test_one\"]\n",
            ),
        ] {
            let (claimed, base) = over_named(name, "worker", Some("worker-base"), body)?;
            let base = base.ok_or("no ceiling")?;
            let over_base = delta(&claimed, &base.rights, &BTreeSet::new());
            assert!(
                over_base.added_tools.contains(&"cargo.test_one".to_owned()),
                "{name}: {body}"
            );
        }
        Ok(())
    }
}
