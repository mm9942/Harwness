//! Agent IR v2 — the typed, serializable, versioned result of lowering
//! (`docs/design/agent-ir-v1.md` §6, ADR 0001, #22 wave 1).
//!
//! [`AgentIr`] is the complete lowering of a resolved agent definition. It
//! carries schema [`AGENT_IR_SCHEMA`], derives `Serialize`/`Deserialize` and
//! rejects unknown fields on every struct (`#[serde(deny_unknown_fields)]`).
//! [`crate::lower_v2::lower_v2`] produces it; [`crate::ExecutableAgentIr`]
//! is a view built from it (`From<&AgentIr>`), so existing consumers keep
//! working.
//!
//! # Opaque strings
//! Only values that are genuinely open stay strings: tool labels, capability
//! labels, selector patterns, work modes, provider/model IDs, validator
//! labels. Closed vocabularies are enums: [`Effort`], [`ReturnContract`],
//! [`Interface`], [`NetworkMode`], section strength/detail/trust.
//!
//! # Snapshot hash v7
//! [`AgentIr::compute_snapshot`] hashes the canonical serialization
//! ([`AgentIr::canonical_json`]) with BLAKE3 under the domain tag
//! [`AGENT_IR_SNAPSHOT_DOMAIN`]. Canonical means: compact JSON, struct fields
//! in declaration order, set-valued lists sorted (authority capabilities,
//! admitted and forbidden tools; the permission manifest is sorted by
//! construction), order-carrying lists in declaration order (validators,
//! context sections and selectors, skills, interfaces), and `trace` plus
//! `snapshot` left out. The only maps are the sorted ones of the persona, so
//! no authored ordering can leak into the hash through a map. Unlike v6 the
//! hash covers the definition version, the instruction text hash, the skill
//! content hashes, the binary settings and the permission manifest. The
//! execution requirements (PL-90, [`ExecutionRequirements`]) are hashed as
//! well; their lists (targets, network hosts) are sorted by construction. The
//! optional WorkDriver settings ([`WorkDriverSpec`], `[work_driver]`) are
//! hashed when present and left out of the JSON entirely when absent, so an IR
//! without them keeps the canonical form and the hash it had before the
//! section existed. The same holds for [`AgentIr::selection`],
//! [`SpawnContract::pass_on_tools`] and
//! [`SpawnContract::child_orchestrators_stated`]: unset they are absent from
//! the JSON, so the domain tag stays v7 and older hashes stay valid. Their
//! lists are sets and are sorted for the hash.
//!
//! # Concurrency
//! All types are `Send + Sync` and immutable after construction.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::context_program::SectionStrength;
use crate::diagnostics::Diagnostic;
use crate::ids::{DefinitionId, Version};
use crate::persona::PersonaDefinition;
use crate::roles::AgentRoleId;

/// Schema label of [`AgentIr`].
pub const AGENT_IR_SCHEMA: &str = "harwness.agent-ir/v2";

/// Runner capability for artifacts that contain typed persona metadata.
/// Legacy definitions do not require this extension.
pub const PERSONA_IR_CAPABILITY: &str = "agent-ir-persona-v1";

/// Runner capability for artifacts whose persona carries `by_language` or
/// `reflection`. Definitions without them do not require this extension. A
/// runner that announces only [`PERSONA_IR_CAPABILITY`] rejects these keys, so
/// a build must refuse it.
pub const PERSONA_FIELDS_IR_CAPABILITY: &str = "agent-ir-persona-fields-v1";

/// Runner capability for artifacts whose IR carries [`AgentIr::selection`],
/// [`SpawnContract::pass_on_tools`] or
/// [`SpawnContract::child_orchestrators_stated`]. Definitions without these
/// fields do not require this extension.
pub const SELECTION_IR_CAPABILITY: &str = "agent-ir-selection-v1";

/// Runner supports explicit launch contracts, required executors and the
/// assignment frame of the v1 child transport.
pub const BOUND_AGENT_IR_CAPABILITY: &str = "agent-ir-bound-v1";

/// Domain tag of the v7 snapshot hash.
pub const AGENT_IR_SNAPSHOT_DOMAIN: &str = "harwness.agent-ir.snapshot/v7";

/// Reasoning-effort level (`[models] effort`, `reasoning_effort`,
/// `[spawn.budget] effort_cap`).
///
/// # Description
/// Mirrors `harw_types::ReasoningEffort` by label; this crate does not depend
/// on `harw-types`. An unknown label is `HARW-MODEL-001`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    /// `minimal`
    Minimal,
    /// `low`
    Low,
    /// `medium`
    Medium,
    /// `high`
    High,
    /// `xhigh`
    Xhigh,
    /// `max`
    Max,
}

impl Effort {
    /// Every level, lowest first.
    pub const ALL: [Effort; 6] = [
        Effort::Minimal,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::Xhigh,
        Effort::Max,
    ];

    /// The label (`"low"`, …).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Effort::Minimal => "minimal",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }

    /// Parses an exact label; `None` for anything else.
    #[must_use]
    pub fn parse(label: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|effort| effort.as_str() == label)
    }
}

/// The known return contracts (`[return] contract`).
///
/// # Description
/// Serialized as the contract label. The first three are validated
/// structurally by `harw_core_bridge::ChildReturnContract`
/// (research finding, envelope, security verdict); the others are
/// text contracts whose label documents the expected shape. A label outside
/// this list is `HARW-RETURN-001` — it no longer falls back to free text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReturnContract {
    /// `harwness.return.research-finding@1`
    #[serde(rename = "harwness.return.research-finding@1")]
    ResearchFinding,
    /// `harwness.return.envelope@1`
    #[serde(rename = "harwness.return.envelope@1")]
    Envelope,
    /// `harwness.security-verdict/v1`
    #[serde(rename = "harwness.security-verdict/v1")]
    SecurityVerdict,
    /// `harwness.return.execution-summary@1`
    #[serde(rename = "harwness.return.execution-summary@1")]
    ExecutionSummary,
    /// `harwness.return.plan-proposal@1`
    #[serde(rename = "harwness.return.plan-proposal@1")]
    PlanProposal,
    /// `harwness.return.coding-task@1`
    #[serde(rename = "harwness.return.coding-task@1")]
    CodingTask,
    /// `harwness.matrix.game-report@1`
    #[serde(rename = "harwness.matrix.game-report@1")]
    MatrixGameReport,
    /// `harwness.matrix.market-estimate@1`
    #[serde(rename = "harwness.matrix.market-estimate@1")]
    MatrixMarketEstimate,
    /// `harwness.matrix.player-move@1`
    #[serde(rename = "harwness.matrix.player-move@1")]
    MatrixPlayerMove,
    /// `harwness.matrix.red-cell-objection@1`
    #[serde(rename = "harwness.matrix.red-cell-objection@1")]
    MatrixRedCellObjection,
    /// `harwness.matrix.umpire-ruling@1`
    #[serde(rename = "harwness.matrix.umpire-ruling@1")]
    MatrixUmpireRuling,
}

impl ReturnContract {
    /// Every known contract.
    pub const ALL: [ReturnContract; 11] = [
        ReturnContract::ResearchFinding,
        ReturnContract::Envelope,
        ReturnContract::SecurityVerdict,
        ReturnContract::ExecutionSummary,
        ReturnContract::PlanProposal,
        ReturnContract::CodingTask,
        ReturnContract::MatrixGameReport,
        ReturnContract::MatrixMarketEstimate,
        ReturnContract::MatrixPlayerMove,
        ReturnContract::MatrixRedCellObjection,
        ReturnContract::MatrixUmpireRuling,
    ];

    /// The contract label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            ReturnContract::ResearchFinding => "harwness.return.research-finding@1",
            ReturnContract::Envelope => "harwness.return.envelope@1",
            ReturnContract::SecurityVerdict => "harwness.security-verdict/v1",
            ReturnContract::ExecutionSummary => "harwness.return.execution-summary@1",
            ReturnContract::PlanProposal => "harwness.return.plan-proposal@1",
            ReturnContract::CodingTask => "harwness.return.coding-task@1",
            ReturnContract::MatrixGameReport => "harwness.matrix.game-report@1",
            ReturnContract::MatrixMarketEstimate => "harwness.matrix.market-estimate@1",
            ReturnContract::MatrixPlayerMove => "harwness.matrix.player-move@1",
            ReturnContract::MatrixRedCellObjection => "harwness.matrix.red-cell-objection@1",
            ReturnContract::MatrixUmpireRuling => "harwness.matrix.umpire-ruling@1",
        }
    }

    /// Parses an exact label; `None` for an unknown contract.
    #[must_use]
    pub fn parse(label: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|contract| contract.as_str() == label)
    }

    /// `true` for contracts the runtime validates structurally
    /// (research finding, envelope, security verdict).
    #[must_use]
    pub const fn is_structured(self) -> bool {
        matches!(
            self,
            ReturnContract::ResearchFinding
                | ReturnContract::Envelope
                | ReturnContract::SecurityVerdict
        )
    }
}

/// The known return validators (`[return] validators`, #22 wave 1B).
///
/// # Description
/// A validator is a cheap structural check the runtime runs on a child's
/// final answer before the contract is evaluated
/// (`harw_core_bridge::return_validators`). The IR keeps validators as
/// labels (declaration order is semantic); lowering rejects a label outside
/// [`ReturnValidator::ALL`] with `HARW-RETURN-002`, so a compiled agent never
/// names a check the runtime cannot run.
///
/// | Label | Check |
/// |---|---|
/// | `non-empty` | the answer contains at least one non-whitespace character |
/// | `json` | the answer (optionally inside one ```` ``` ```` fence) is valid JSON |
/// | `json-object` | like `json`, and the top-level value is an object |
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReturnValidator {
    /// `non-empty`
    NonEmpty,
    /// `json`
    Json,
    /// `json-object`
    JsonObject,
}

impl ReturnValidator {
    /// Every known validator.
    pub const ALL: [ReturnValidator; 3] = [
        ReturnValidator::NonEmpty,
        ReturnValidator::Json,
        ReturnValidator::JsonObject,
    ];

    /// The label (`"non-empty"`, …).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            ReturnValidator::NonEmpty => "non-empty",
            ReturnValidator::Json => "json",
            ReturnValidator::JsonObject => "json-object",
        }
    }

    /// Parses an exact label; `None` for an unknown validator.
    #[must_use]
    pub fn parse(label: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|validator| validator.as_str() == label)
    }

    /// The known labels joined by `", "` (for help texts).
    #[must_use]
    pub fn known_labels() -> String {
        Self::ALL
            .iter()
            .map(|validator| validator.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// An interface a compiled agent binary can expose (`[binary] interfaces`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Interface {
    /// One-shot command line.
    Cli,
    /// Interactive loop in the terminal.
    Repl,
    /// MCP server.
    Mcp,
    /// HTTP/JSON API.
    Http,
    /// Mini TUI.
    Tui,
}

impl Interface {
    /// Every interface.
    pub const ALL: [Interface; 5] = [
        Interface::Cli,
        Interface::Repl,
        Interface::Mcp,
        Interface::Http,
        Interface::Tui,
    ];

    /// The label (`"cli"`, …).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Interface::Cli => "cli",
            Interface::Repl => "repl",
            Interface::Mcp => "mcp",
            Interface::Http => "http",
            Interface::Tui => "tui",
        }
    }

    /// Parses an exact label.
    #[must_use]
    pub fn parse(label: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|interface| interface.as_str() == label)
    }
}

/// How a compiled binary runs its child agents (`[binary] child_execution`).
///
/// # Description
/// `Job` starts each child as a separate process through the job system
/// (`harw-tool-job`); this is the default for compiled binaries. `InProcess`
/// keeps the legacy in-process spawner, which is how harw itself always
/// runs its children regardless of this setting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChildExecution {
    /// Each child runs as a separate job-managed process (the default).
    #[default]
    Job,
    /// Children run in-process, like inside harw itself.
    InProcess,
}

impl ChildExecution {
    /// The label (`"job"`, `"in-process"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            ChildExecution::Job => "job",
            ChildExecution::InProcess => "in-process",
        }
    }

    /// Parses an exact label.
    #[must_use]
    pub fn parse(label: &str) -> Option<Self> {
        match label {
            "job" => Some(ChildExecution::Job),
            "in-process" => Some(ChildExecution::InProcess),
            _ => None,
        }
    }

    /// `true` for [`ChildExecution::Job`], the default that the snapshot
    /// hash and the golden IR JSON must not see (`#[serde(skip_serializing_if)]`).
    #[must_use]
    pub const fn is_default(&self) -> bool {
        matches!(self, ChildExecution::Job)
    }
}

/// Network mode of the permission manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkMode {
    /// No network tool is admitted.
    Off,
    /// Network tools are admitted; only [`NetworkPermissions::hosts`] may be
    /// reached (an empty list reaches nothing unless the runtime's own egress
    /// policy is narrower still — the rule is min(manifest, runtime)).
    Allowlist,
}

/// The authority ceiling (`[authority] capabilities`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Authority {
    /// Capability labels in resolution order (sorted only for hashing).
    pub capabilities: Vec<String>,
}

/// The instruction text of the agent.
///
/// # Description
/// From `instructions_file` (relative to the agent directory of the file
/// that sets it) or, without that key, from `system.md` next to the
/// definition if the loader finds one. `source` is the relative file name as
/// declared, never an absolute path (the hash must not depend on where the
/// definition lives). `blake3` is the hex digest of `text`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Instructions {
    /// The instruction text; empty if the agent has none.
    pub text: String,
    /// Relative source file name, `None` without instructions.
    pub source: Option<String>,
    /// BLAKE3 hex digest of `text`.
    pub blake3: String,
}

impl Instructions {
    /// Builds instructions and computes their digest.
    #[must_use]
    pub fn new(text: String, source: Option<String>) -> Self {
        let blake3 = blake3::hash(text.as_bytes()).to_hex().to_string();
        Self {
            text,
            source,
            blake3,
        }
    }

    /// No instructions (empty text, no source).
    #[must_use]
    pub fn none() -> Self {
        Self::new(String::new(), None)
    }
}

/// Admitted and forbidden tools (`[tools]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolSurface {
    /// Admitted tool labels, declaration order.
    pub admitted: Vec<String>,
    /// Forbidden tool labels, declaration order.
    pub forbidden: Vec<String>,
}

/// Resource budget of a spawned session (`[spawn.budget]`).
///
/// # Description
/// `None` means "the definition makes no statement" — the runtime applies
/// its own conservative default, never "unlimited".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    /// Model tokens over the whole session.
    pub max_tokens: Option<u64>,
    /// Tool calls over the whole session.
    pub max_tool_calls: Option<u32>,
    /// Wall-clock seconds.
    pub max_wall_secs: Option<u64>,
    /// Highest effort level.
    pub effort_cap: Option<Effort>,
}

/// `child_orchestrators = ["*"]`: every child orchestrator the roster admits.
///
/// # Description
/// The runtime expands it to exact names; it is never a name itself. Only
/// root orchestrators and user-interface agents may use it
/// (`HARW-ROLE-003`).
pub const ANY_CHILD_ORCHESTRATOR: &str = "*";

/// Explicit intent of a temporary grant. The installed Plan 27 owner can
/// authorize a worker start only. A supervisor appointment is a separate
/// exact spawn edge. Neither edge mints a delegable grant.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantDistribution {
    /// Existing Plan 27 protocol. No permission until the live checks pass.
    #[default]
    WorkerExecution,
    /// Appoint a supervisor by grant instead of a compiled appointment.
    AppointSupervisor,
    /// Issue an attenuated grant to a named distributor.
    IssueDerived,
    /// Spend a distributor's bounded authority to issue a descendant.
    DistributeDerived,
}

impl GrantDistribution {
    /// No runtime owner currently verifies the parent grant, user mandate,
    /// family/clan/cell membership, version, expiry, budget and revocation
    /// together. Reject both onward operations even with a named recipient.
    pub fn require_worker_only(self) -> Result<(), &'static str> {
        match self {
            Self::WorkerExecution => Ok(()),
            Self::AppointSupervisor => Err("an appointment requires an exact supervisor binding"),
            Self::IssueDerived | Self::DistributeDerived => Err("derived grant owner unavailable"),
        }
    }

    /// Administration is never an ordinary execution grant.
    #[must_use]
    pub fn transferable(tool: &str) -> bool {
        !tool.is_empty() && tool.trim() == tool && !tool.contains('*')
            && !matches!(tool, "py3.plan" | "agent.grant" | "agent.revoke_grant"
                | "agent.issue_derived" | "agent.distribute_derived" | "agent.appoint_supervisor")
    }
}

/// Spawn parameters (`[spawn]`, `[delegation]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnContract {
    /// Maximum spawn depth below this agent (`None`: runtime limit).
    pub max_depth: Option<u32>,
    /// Exact child-orchestrator role names this agent may create, or
    /// [`ANY_CHILD_ORCHESTRATOR`].
    pub child_orchestrators: Vec<String>,
    /// `[delegation] targets`: named delegation targets (a filter over the
    /// visible targets, never an extension); `None` without the table.
    pub delegation_targets: Option<Vec<String>>,
    /// Opaque workspace hint.
    pub workspace_hint: Option<String>,
    /// `None` if `[spawn.budget]` is absent; `Some` (possibly all-`None`)
    /// if it is present — two different statements.
    pub budget: Option<Budget>,
    /// `[delegation] pass_on_tools`: tools this agent may pass on to its
    /// children without holding them itself. It never admits a tool for the
    /// agent's own calls.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pass_on_tools: Vec<String>,
    /// Whether `child_orchestrators` was stated at all. Recorded for the role
    /// `user-interface` only: there a missing key means the runtime default,
    /// while `[]` means none. Always `false` for every other role.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub child_orchestrators_stated: bool,
}

/// What an agent is for (`[selection]`): the data a runtime chooses a
/// definition by.
///
/// # Description
/// Never inherited through `extends` and never contributed by a mixin or a
/// patch (`HARW-RESOLVE-008`). It grants nothing: `requires` only names tools
/// the definition admits anyway and cannot work without.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    /// Lowercase task kinds, at most [`Self::MAX_TASK_KINDS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_kinds: Vec<String>,
    /// Words that suggest this agent, at most [`Self::MAX_KEYWORDS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
    /// Whether this is the generic definition of its role.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub generic: bool,
    /// Admitted tools without which the agent must not start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
}

impl Selection {
    /// Most task kinds one definition may declare.
    pub const MAX_TASK_KINDS: usize = 4;
    /// Most keywords one definition may declare.
    pub const MAX_KEYWORDS: usize = 24;
}

/// Shape of the work unit (`[job]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    /// Symbolic goal kind.
    pub goal_kind: Option<String>,
}

/// Lifecycle transitions (`[lifecycle]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lifecycle {
    /// Whether the agent may pause (default `false`, the fail-closed side).
    pub allow_pause: bool,
    /// Whether the agent may be re-run.
    pub allow_rerun: bool,
    /// Total attempts including the first (`None`: runtime limit).
    pub max_attempts: Option<u32>,
}

/// One section of a bound context program.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextSection {
    /// Section name, e.g. `"history.tail"`.
    pub name: String,
    /// Strength (normal or must-include).
    pub strength: SectionStrength,
    /// Rendering detail.
    pub detail: harw_context::DetailMode,
    /// Minimum trust class.
    pub trust: harw_context::TrustClass,
}

/// Context assembly (`[context]` plus the bound program).
///
/// # Description
/// `must_include`/`exclude` are the effective selectors the runtime checks
/// at child start (program sections inside the ceiling, then inline
/// selectors). `sections` is the complete bound program — strength, detail
/// and trust of every section, which the legacy lowering dropped; `deferred`
/// names the program's must-include sections outside the ceiling.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextProgram {
    /// Bound library name (`"explore"`), `None` without a binding.
    pub program: Option<String>,
    /// Canonical ID of the bound program.
    pub program_id: Option<String>,
    /// Effective context policy label.
    pub policy: Option<String>,
    /// All sections of the bound program, declaration order.
    pub sections: Vec<ContextSection>,
    /// Effective must-include selectors, declaration order.
    pub must_include: Vec<String>,
    /// Effective exclusions, declaration order.
    pub exclude: Vec<String>,
    /// Must-include sections of the program outside the ceiling.
    pub deferred: Vec<String>,
}

/// Return handling (`[return]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReturnPipeline {
    /// The return contract; `None` if the definition names none.
    pub contract: Option<ReturnContract>,
    /// Validator labels, declaration order.
    pub validators: Vec<String>,
}

/// A `provider/model` reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRef {
    /// Provider ID.
    pub provider: String,
    /// Model ID at that provider.
    pub model: String,
}

/// Model preferences (`[models]`, DSL §8.1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Models {
    /// Preferred provider ID.
    pub provider: Option<String>,
    /// Preferred model ID.
    pub model: Option<String>,
    /// Preferred effort.
    pub effort: Option<Effort>,
    /// Fallbacks in order.
    pub fallbacks: Vec<ModelRef>,
    /// Environment variables the agent needs (names only).
    pub required_env: Vec<String>,
}

/// Execution limits (`[limits]`, DSL §8).
///
/// # Description
/// No built-in definition sets `[limits]` today; the keys are the ones the
/// DSL documents (§7, §8).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// Tool calls.
    pub max_tool_calls: Option<u32>,
    /// Agent-tool calls.
    pub max_agent_tool_calls: Option<u32>,
    /// Wall-clock seconds.
    pub max_wall_time_seconds: Option<u64>,
    /// Context tokens.
    pub max_context_tokens: Option<u64>,
}

/// Work contract (`[work]`), exactly the keys the bundled definitions use.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Work {
    /// Work mode label (open vocabulary, e.g. `"analysis"`).
    pub mode: Option<String>,
    /// May write code.
    pub may_write_code: Option<bool>,
    /// May research the web.
    pub may_research_web: Option<bool>,
    /// May change the plan.
    pub may_change_plan: Option<bool>,
    /// Aggregates child returns.
    pub aggregates_child_returns: Option<bool>,
}

/// Research contract (`[research]`), exactly the keys the bundled
/// definitions use.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Research {
    /// Source classes, declaration order.
    pub sources: Vec<String>,
    /// Freshness requirement label.
    pub freshness: Option<String>,
    /// Whether primary sources are required.
    pub primary_sources_required: Option<bool>,
    /// Output format label.
    pub output: Option<String>,
    /// Package ecosystems.
    pub ecosystems: Vec<String>,
    /// May write code.
    pub may_write_code: Option<bool>,
    /// Tradecraft methods.
    pub tradecraft: Vec<String>,
}

/// Verification settings (`[verification]`, DSL §8/§19).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verification {
    /// Verification profile label.
    pub profile: Option<String>,
    /// Verification commands, declaration order.
    pub commands: Vec<String>,
}

/// WorkDriver settings of an orchestrator (`[work_driver]`, DSL §8.3).
///
/// # Description
/// Present only when the definition has a `[work_driver]` table. Every
/// numeric field carries its effective value: the lowering fills the
/// documented defaults ([`Self::DEFAULT_MAX_ITERATIONS`], …) and has already
/// checked the ranges (`HARW-DRIVER-002`) and the delegation rights
/// (`HARW-DRIVER-004`: the definition may delegate to `worker_role` and
/// `judge_role`). The role names are registry role names; whether such a
/// role exists is checked by the consumer that knows the roster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkDriverSpec {
    /// Upper bound of driver iterations (`1..=`[`Self::MAX_ITERATIONS`]).
    pub max_iterations: u32,
    /// Workers running at the same time
    /// (`1..=`[`Self::MAX_PARALLEL_WORKERS`]).
    pub max_parallel_workers: u32,
    /// Attempts per worker task including the first
    /// (`1..=`[`Self::MAX_ATTEMPTS_PER_WORKER`]); defaults to
    /// `[lifecycle] max_attempts`, else [`Self::DEFAULT_MAX_ATTEMPTS_PER_WORKER`].
    pub max_attempts_per_worker: u32,
    /// Iterations without progress after which the driver stops
    /// (`1..=max_iterations`).
    pub stall_iterations: u32,
    /// Role the driver delegates work items to.
    pub worker_role: String,
    /// Optional evaluator role that judges worker results.
    pub judge_role: Option<String>,
    /// Verification commands, declaration order (same shape as
    /// [`Verification::commands`]).
    pub verify: Vec<String>,
    /// Token budget of the whole drive; `None`: no own bound.
    pub token_budget: Option<u64>,
    /// Wall-clock budget of the whole drive in seconds; `None`: no own bound.
    pub wall_budget_secs: Option<u64>,
}

impl WorkDriverSpec {
    /// Default of [`Self::max_iterations`].
    pub const DEFAULT_MAX_ITERATIONS: u32 = 8;
    /// Default of [`Self::max_parallel_workers`].
    pub const DEFAULT_MAX_PARALLEL_WORKERS: u32 = 4;
    /// Default of [`Self::max_attempts_per_worker`] without
    /// `[lifecycle] max_attempts`.
    pub const DEFAULT_MAX_ATTEMPTS_PER_WORKER: u32 = 4;
    /// Default of [`Self::stall_iterations`] (capped at `max_iterations`).
    pub const DEFAULT_STALL_ITERATIONS: u32 = 2;
    /// Largest allowed [`Self::max_iterations`].
    pub const MAX_ITERATIONS: u32 = 1000;
    /// Largest allowed [`Self::max_parallel_workers`].
    pub const MAX_PARALLEL_WORKERS: u32 = 64;
    /// Largest allowed [`Self::max_attempts_per_worker`].
    pub const MAX_ATTEMPTS_PER_WORKER: u32 = 100;
}

/// One skill reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillEntry {
    /// Skill name (`[a-z0-9-]{1,64}`).
    pub name: String,
    /// Content hash, filled by the compiler (`ResolveSkills`); `None` after
    /// lowering.
    pub hash: Option<String>,
}

/// Skills of the agent, resolution order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Skills {
    /// Entries, resolution order.
    pub entries: Vec<SkillEntry>,
}

impl Skills {
    /// The skill names, resolution order.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.entries
            .iter()
            .map(|entry| entry.name.clone())
            .collect()
    }
}

/// Settings of a compiled binary (`[binary]`, DSL §8.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binary {
    /// Binary name; defaults to the specialization.
    pub name: String,
    /// Interfaces built in by default, declaration order, no duplicates.
    pub interfaces: Vec<Interface>,
    /// Interface used when none is chosen; one of `interfaces`.
    pub default_interface: Interface,
    /// How the binary runs its child agents; `Job` by default.
    #[serde(default, skip_serializing_if = "ChildExecution::is_default")]
    pub child_execution: ChildExecution,
}

/// Filesystem part of the permission manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilesystemPermissions {
    /// Any workspace-reading tool is admitted.
    pub read: bool,
    /// Any workspace-writing tool (`fs.write`, `fs.edit`) is admitted.
    pub write: bool,
    /// Where writes may land: the spawn workspace hint, else the symbolic
    /// [`WORKSPACE_WRITE_PATH`]; empty without write tools.
    pub write_paths: Vec<String>,
    /// Admitted tools that write outside the workspace file tree
    /// (definition/skill proposals, …), sorted.
    pub other_write_tools: Vec<String>,
}

/// Network part of the permission manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkPermissions {
    /// Mode.
    pub mode: NetworkMode,
    /// Admitted network tools, sorted.
    pub tools: Vec<String>,
    /// Reachable hosts from `[network] hosts`, sorted.
    pub hosts: Vec<String>,
}

/// Spawn part of the permission manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnPermissions {
    /// Maximum depth; `0` if the definition states none (conservative).
    pub max_depth: u32,
    /// Child orchestrators, sorted.
    pub child_orchestrators: Vec<String>,
    /// Delegation targets, sorted (empty without `[delegation]`).
    pub delegation_targets: Vec<String>,
}

/// The rights manifest derived from the IR (explicit and conservative).
///
/// # Description
/// Derived, never declared: tools are the admitted minus the forbidden ones,
/// network, write, shell and host flags follow from the tool labels, the
/// budget and spawn limits from `[spawn]`, required environment variables
/// from `[models]`. A runtime grants min(manifest, flags, local rules).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permissions {
    /// Effective tools (admitted, not forbidden), sorted, unique.
    pub tools: Vec<String>,
    /// Forbidden tools, sorted, unique.
    pub forbidden_tools: Vec<String>,
    /// Authority capabilities, sorted, unique.
    pub capabilities: Vec<String>,
    /// Filesystem access.
    pub filesystem: FilesystemPermissions,
    /// Network access.
    pub network: NetworkPermissions,
    /// A shell or process-starting tool is admitted.
    pub shell: bool,
    /// A host-level tool (outside the sandbox) is admitted.
    pub host: bool,
    /// Spawn limits.
    pub spawn: SpawnPermissions,
    /// Budget.
    pub budget: Option<Budget>,
    /// Required environment variables, sorted, unique.
    pub required_env: Vec<String>,
}

/// Symbolic write path meaning "the session's workspace root".
pub const WORKSPACE_WRITE_PATH: &str = "$WORKSPACE";

/// One resolution step (mirror of [`crate::resolved::ResolutionStep`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceStep {
    /// Canonical ID of the applied definition.
    pub source: String,
    /// `"base"`, `"mixin"` or `"patch"`.
    pub kind: String,
    /// Time of application (RFC 3339).
    #[serde(with = "time::serde::rfc3339")]
    pub applied_at: OffsetDateTime,
}

/// Provenance: resolution steps and non-error diagnostics. Not hashed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trace {
    /// Resolution steps.
    pub steps: Vec<TraceStep>,
    /// Warnings and notes from lowering.
    pub diagnostics: Vec<Diagnostic>,
}

impl Trace {
    /// `true` without steps and diagnostics.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty() && self.diagnostics.is_empty()
    }
}

/// One execution target of a compiled agent (PL-90).
///
/// # Description
/// `os` uses `std::env::consts::OS` spelling (`"linux"`, `"macos"`, …);
/// `arch` uses `std::env::consts::ARCH` spelling, `None` for any
/// architecture of that OS.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetSpec {
    /// Operating system.
    pub os: String,
    /// Architecture, `None` for any.
    #[serde(default)]
    pub arch: Option<String>,
}

impl TargetSpec {
    /// Parses a rustc target triple (`x86_64-unknown-linux-gnu`,
    /// `aarch64-apple-darwin`, `x86_64-pc-windows-msvc`) into OS and arch.
    ///
    /// # Description
    /// The first component is the architecture; the OS is recognized from
    /// the remaining components (`linux`, `darwin` → `macos`, `windows`,
    /// else the third component verbatim). `None` for a triple with fewer
    /// than two components.
    #[must_use]
    pub fn from_triple(triple: &str) -> Option<Self> {
        let parts: Vec<&str> = triple.split('-').filter(|part| !part.is_empty()).collect();
        let (arch, rest) = parts.split_first()?;
        if rest.is_empty() {
            return None;
        }
        // The Linux kernel component is also present in Android triples.
        let os = if rest.contains(&"android") || rest.contains(&"androideabi") {
            "android".to_owned()
        } else if rest.contains(&"linux") {
            "linux".to_owned()
        } else if rest.contains(&"darwin") || rest.contains(&"macos") {
            "macos".to_owned()
        } else if rest.contains(&"windows") {
            "windows".to_owned()
        } else {
            let part = rest.get(1).or_else(|| rest.first())?;
            (*part).to_owned()
        };
        Some(Self {
            os,
            arch: Some((*arch).to_owned()),
        })
    }

    /// `os` or `os/arch`.
    #[must_use]
    pub fn label(&self) -> String {
        match &self.arch {
            Some(arch) => format!("{}/{arch}", self.os),
            None => self.os.clone(),
        }
    }
}

/// What network access the compiled agent needs (PL-90).
///
/// # Description
/// Ordered from narrowest to widest: [`Self::None`] < [`Self::ProxyOnly`] <
/// [`Self::Hosts`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkRequirement {
    /// No network at all (no network tool admitted).
    #[default]
    None,
    /// Network tools are admitted but name no host: every request goes
    /// through the runtime's mediated egress (proxy/allowlist of the
    /// runtime), never direct.
    ProxyOnly,
    /// Network tools are admitted for exactly these hosts (sorted, unique).
    Hosts(Vec<String>),
}

impl NetworkRequirement {
    /// Rank for the "widest" comparison.
    const fn rank(&self) -> u8 {
        match self {
            Self::None => 0,
            Self::ProxyOnly => 1,
            Self::Hosts(_) => 2,
        }
    }

    /// The wider of two requirements; two host lists are merged (sorted,
    /// unique).
    #[must_use]
    pub fn widest(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Hosts(left), Self::Hosts(right)) => {
                let mut hosts: Vec<String> = left.iter().chain(right).cloned().collect();
                hosts.sort();
                hosts.dedup();
                Self::Hosts(hosts)
            }
            _ if other.rank() > self.rank() => other.clone(),
            _ => self.clone(),
        }
    }

    /// `none`, `proxy_only` or `hosts: a, b`.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::None => "none".to_owned(),
            Self::ProxyOnly => "proxy_only".to_owned(),
            Self::Hosts(hosts) => format!("hosts: {}", hosts.join(", ")),
        }
    }
}

/// How strongly a sandbox guarantee is required (PL-90).
///
/// # Description
/// Ordered `NotNeeded < BestEffort < Required`. The job runner maps it to
/// its enforcement state: a `Required` guarantee the target cannot enforce
/// refuses admission, a `BestEffort` one is applied where available and
/// reported otherwise. (The mapping lives in the runner: this crate is layer
/// B and must not depend on the job layer.)
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RequirementLevel {
    /// The agent does not need the guarantee.
    #[default]
    NotNeeded,
    /// Apply it where the target can; its absence is reported, not fatal.
    BestEffort,
    /// The target must enforce it or refuse the agent.
    Required,
}

impl RequirementLevel {
    /// `not_needed`, `best_effort`, `required`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotNeeded => "not_needed",
            Self::BestEffort => "best_effort",
            Self::Required => "required",
        }
    }
}

/// Required sandbox guarantees, one level each (PL-90).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxRequirementLevels {
    /// Filesystem confinement (Landlock or equivalent).
    pub filesystem: RequirementLevel,
    /// Network confinement of started processes.
    pub network: RequirementLevel,
    /// `no_new_privs` for started processes.
    pub no_new_privs: RequirementLevel,
    /// Dropped capabilities for started processes.
    pub capabilities: RequirementLevel,
    /// Resource limits (memory, pids, time) for started processes.
    pub resource_limits: RequirementLevel,
}

impl SandboxRequirementLevels {
    /// Field-wise maximum.
    #[must_use]
    pub fn strongest(self, other: Self) -> Self {
        Self {
            filesystem: self.filesystem.max(other.filesystem),
            network: self.network.max(other.network),
            no_new_privs: self.no_new_privs.max(other.no_new_privs),
            capabilities: self.capabilities.max(other.capabilities),
            resource_limits: self.resource_limits.max(other.resource_limits),
        }
    }
}

/// Numeric resource limits the agent asks the runtime to enforce (PL-90);
/// `None` makes no statement (the runtime's own default applies).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceRequirements {
    /// Memory ceiling in bytes.
    pub memory_max_bytes: Option<u64>,
    /// Maximum number of processes/threads.
    pub pids_max: Option<u64>,
    /// Wall-clock timeout in seconds.
    pub wall_timeout_secs: Option<u64>,
}

impl ResourceRequirements {
    /// `true` if a limit needs kernel resource control (memory or pids; a
    /// wall timeout is a timer, not a cgroup).
    #[must_use]
    pub const fn needs_cgroup(&self) -> bool {
        self.memory_max_bytes.is_some() || self.pids_max.is_some()
    }
}

/// Kernel features the agent's guarantees rely on (PL-90).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernelRequirements {
    /// Landlock (filesystem confinement of started processes).
    pub landlock: bool,
    /// cgroup v2 (memory/pids limits).
    pub cgroup_v2: bool,
    /// Unprivileged user namespaces.
    pub user_namespaces: bool,
}

/// What a compiled agent needs from the machine that executes it (PL-90,
/// ecosystem architecture §12, §35).
///
/// # Description
/// Separates "can harw compile here?" from "can this artifact execute on
/// this target with its required guarantees?". Filled by the compiler pass
/// `DeriveRequirements` from the pruned permission manifest; the lowerer
/// leaves the default (nothing required). Part of the hashed canonical form.
/// A runtime admits the agent only if it can meet every `Required` level
/// and kernel feature; the child closure unions the requirements of every
/// embedded child into the parent ([`Self::union_child`]).
///
/// Clamping at runtime ([`AgentIr::clamped_to`]) keeps the compiled
/// requirements: they describe the artifact, not the live grant.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionRequirements {
    /// Admissible targets, sorted; empty means any target (the build
    /// target when the compiler was given none).
    pub targets: Vec<TargetSpec>,
    /// A tool that starts processes is admitted.
    pub process_exec: bool,
    /// A tool that acts on the host outside the sandbox is admitted.
    pub host_access: bool,
    /// Model/tool network egress.
    pub network: NetworkRequirement,
    /// A separately provisioned job-scoped encrypted IPC broker is required.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local_broker: bool,
    /// A tool that writes (workspace or elsewhere) is admitted.
    pub filesystem_write: bool,
    /// Sandbox guarantee levels.
    pub sandbox: SandboxRequirementLevels,
    /// Numeric resource limits.
    pub resources: ResourceRequirements,
    /// Kernel features.
    pub kernel: KernelRequirements,
    /// The DoD eBPF monitor must be present.
    pub dod_ebpf: bool,
}

impl ExecutionRequirements {
    /// Unions a child's requirements into these (the parent's).
    ///
    /// # Description
    /// The artifact runs the whole family on one target, so the parent's
    /// requirements must cover every embedded child:
    /// - booleans (`process_exec`, `host_access`, `filesystem_write`,
    ///   `dod_ebpf`, every kernel feature): OR;
    /// - sandbox levels: field-wise maximum;
    /// - network: the widest ([`NetworkRequirement::widest`]; host lists
    ///   merge);
    /// - targets: an empty list (any) takes the other side; two non-empty
    ///   lists intersect (the family must run on a common target). A
    ///   disjoint pair keeps the parent's list — children are compiled with
    ///   the parent's target, so this cannot arise from one build;
    /// - resources: **not** merged. Numeric limits are per agent — every
    ///   child entry keeps its own IR with its own limits, which the runner
    ///   applies to that child's job. Only their consequences propagate: a
    ///   child's `resource_limits` level and `kernel.cgroup_v2` are unioned
    ///   above.
    #[must_use]
    pub fn union_child(&self, child: &Self) -> Self {
        let targets = if self.targets.is_empty() {
            child.targets.clone()
        } else if child.targets.is_empty() {
            self.targets.clone()
        } else {
            let common: Vec<TargetSpec> = self
                .targets
                .iter()
                .filter(|target| child.targets.contains(target))
                .cloned()
                .collect();
            if common.is_empty() {
                self.targets.clone()
            } else {
                common
            }
        };
        Self {
            targets,
            process_exec: self.process_exec || child.process_exec,
            host_access: self.host_access || child.host_access,
            network: self.network.widest(&child.network),
            local_broker: self.local_broker,
            filesystem_write: self.filesystem_write || child.filesystem_write,
            sandbox: self.sandbox.strongest(child.sandbox),
            resources: self.resources,
            kernel: KernelRequirements {
                landlock: self.kernel.landlock || child.kernel.landlock,
                cgroup_v2: self.kernel.cgroup_v2 || child.kernel.cgroup_v2,
                user_namespaces: self.kernel.user_namespaces || child.kernel.user_namespaces,
            },
            dod_ebpf: self.dod_ebpf || child.dod_ebpf,
        }
    }
}

/// A computed v7 snapshot identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentIrSnapshot {
    /// Always [`AGENT_IR_SNAPSHOT_DOMAIN`] for snapshots of this version.
    pub domain: String,
    /// Lowercase hex BLAKE3 digest.
    pub digest: String,
}

/// Authored launch obligations. These can strengthen the classifier's
/// requirements but cannot grant tools, network access or process rights.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchContract {
    /// Confinement requested independently of individual tool policies.
    pub sandbox: SandboxRequirementLevels,
    /// Optional positive ceilings. Supplying a ceiling demands enforcement.
    pub memory_max_bytes: Option<u64>,
    /// Maximum number of processes or threads in the launch scope.
    pub pids_max: Option<u64>,
}

impl LaunchContract {
    /// Refuse malformed declarations, including an empty contract.
    #[must_use]
    pub fn valid(self) -> bool {
        self.memory_max_bytes != Some(0) && self.pids_max != Some(0)
            && (self.sandbox != SandboxRequirementLevels::default()
                || self.memory_max_bytes.is_some() || self.pids_max.is_some())
    }

    /// Apply the contract monotonically, retaining stricter inferred limits.
    pub fn strengthen(self, req: &mut ExecutionRequirements) {
        req.sandbox = req.sandbox.strongest(self.sandbox);
        req.resources.memory_max_bytes = min_option(req.resources.memory_max_bytes, self.memory_max_bytes);
        req.resources.pids_max = min_option(req.resources.pids_max, self.pids_max);
        if req.resources.needs_cgroup() {
            req.sandbox.resource_limits = RequirementLevel::Required;
            req.kernel.cgroup_v2 = true;
        }
    }

    /// A host probe cannot prove isolation of an already running process.
    #[must_use]
    pub fn needs_enforced_launch(self) -> bool {
        let s = self.sandbox;
        self.memory_max_bytes.is_some() || self.pids_max.is_some()
            || [s.filesystem, s.network, s.no_new_privs, s.capabilities, s.resource_limits]
                .contains(&RequirementLevel::Required)
    }
}

/// The typed, serializable Agent IR v2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentIr {
    /// Always [`AGENT_IR_SCHEMA`].
    pub schema: String,
    /// Definition ID.
    pub id: DefinitionId,
    /// Definition version (part of the hash).
    pub version: Version,
    /// Display name.
    pub name: Option<String>,
    /// Description.
    pub description: Option<String>,
    /// Typed persona metadata. Absent metadata contributes no canonical bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<PersonaDefinition>,
    /// Authoritative role.
    pub role: AgentRoleId,
    /// Non-empty specialization.
    pub specialization: String,
    /// Default reasoning effort.
    pub reasoning_effort: Option<Effort>,
    /// Authority ceiling.
    pub authority: Authority,
    /// Instructions.
    pub instructions: Instructions,
    /// Tool surface.
    pub tools: ToolSurface,
    /// Spawn contract.
    pub spawn: SpawnContract,
    /// Job template.
    pub job: Job,
    /// Lifecycle.
    pub lifecycle: Lifecycle,
    /// Context program.
    pub context: ContextProgram,
    /// Return pipeline (serialized as `return`).
    #[serde(rename = "return")]
    pub return_pipeline: ReturnPipeline,
    /// `[models]`, if present.
    pub models: Option<Models>,
    /// `[limits]`, if present.
    pub limits: Option<Limits>,
    /// `[work]`, if present.
    pub work: Option<Work>,
    /// `[research]`, if present.
    pub research: Option<Research>,
    /// `[verification]`, if present.
    pub verification: Option<Verification>,
    /// `[work_driver]`, if present. Absent from the JSON when `None`, so the
    /// canonical form and the v7 snapshot of an IR without the table are
    /// unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_driver: Option<WorkDriverSpec>,
    /// `[selection]`; `Some` means the table is present, even if it is empty.
    /// Absent from the JSON when `None`, like [`Self::work_driver`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<Selection>,
    /// Skills.
    pub skills: Skills,
    /// Binary settings.
    pub binary: Binary,
    /// Rights manifest.
    pub permissions: Permissions,
    /// Optional authored [requires] table. Explicit null is invalid on the artifact wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_contract: Option<LaunchContract>,
    /// Execution requirements (PL-90); filled by the compiler, the default
    /// (nothing required) after lowering.
    #[serde(default)]
    pub requirements: ExecutionRequirements,
    /// Provenance (not hashed).
    #[serde(default, skip_serializing_if = "Trace::is_empty")]
    pub trace: Trace,
    /// The v7 snapshot of this IR (not hashed itself).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<AgentIrSnapshot>,
}

impl AgentIr {
    /// Decode exactly the shape emitted by the compiler. Required nullable
    /// fields retain explicit null. Optional, omitted fields cannot instead
    /// contain null. The check applies recursively to nested structures.
    ///
    /// # Errors
    /// Malformed or noncanonical field presence, snapshot or identity.
    pub fn decode_artifact(value: &serde_json::Value, id: &str) -> Result<Self, serde_json::Error> {
        use serde::de::Error as _;
        let ir: Self = serde_json::from_value(value.clone())?;
        if &serde_json::to_value(&ir)? != value {
            return Err(serde_json::Error::custom("noncanonical AgentIR field presence"));
        }
        if !ir.verify_snapshot() || !ir.has_valid_binding(id) {
            return Err(serde_json::Error::custom("invalid AgentIR identity, requirements or snapshot"));
        }
        Ok(ir)
    }

    /// The form that is hashed: `trace` and `snapshot` removed, set-valued
    /// lists sorted.
    #[must_use]
    fn canonical_form(&self) -> AgentIr {
        let mut canonical = self.clone();
        canonical.trace = Trace::default();
        canonical.snapshot = None;
        canonical.authority.capabilities.sort();
        canonical.tools.admitted.sort();
        canonical.tools.forbidden.sort();
        canonical.spawn.pass_on_tools.sort();
        if let Some(selection) = &mut canonical.selection {
            selection.task_kinds.sort();
            selection.keywords.sort();
            selection.requires.sort();
        }
        canonical
    }

    /// The canonical serialization (§ module docs, "Snapshot hash v7").
    ///
    /// # Description
    /// Compact JSON of [`Self::canonical_form`]. Serialization cannot fail
    /// for this type (only maps with string or unit-variant keys, no fallible
    /// custom serializers among the hashed fields); should it ever fail, the
    /// result is empty and [`Self::verify_snapshot`] reports a mismatch rather
    /// than panicking.
    #[must_use]
    pub fn canonical_json(&self) -> Vec<u8> {
        serde_json::to_vec(&self.canonical_form()).unwrap_or_default()
    }

    /// Computes the v7 snapshot over the canonical serialization.
    #[must_use]
    pub fn compute_snapshot(&self) -> AgentIrSnapshot {
        let mut hasher = blake3::Hasher::new();
        let domain = AGENT_IR_SNAPSHOT_DOMAIN.as_bytes();
        let length = u32::try_from(domain.len()).unwrap_or(u32::MAX);
        hasher.update(&length.to_le_bytes());
        hasher.update(domain);
        hasher.update(&self.canonical_json());
        AgentIrSnapshot {
            domain: AGENT_IR_SNAPSHOT_DOMAIN.to_owned(),
            digest: hasher.finalize().to_hex().to_string(),
        }
    }

    /// Returns `self` with [`Self::snapshot`] set to the computed snapshot.
    #[must_use]
    pub fn with_snapshot(mut self) -> Self {
        self.snapshot = Some(self.compute_snapshot());
        self
    }

    /// `true` if this IR uses the supported schema and its snapshot equals a
    /// fresh computation (same domain, same digest).
    #[must_use]
    pub fn verify_snapshot(&self) -> bool {
        self.schema == AGENT_IR_SCHEMA
            && self.has_valid_persona_role()
            && self
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| *snapshot == self.compute_snapshot())
    }

    /// Verify the consumer side of a named spawn edge. A delegation
    /// filter does not grant an assigned orchestrator its own child role.
    #[must_use]
    pub fn admits_child_binding(&self, name: &str, child: &AgentIr) -> bool {
        if !crate::roles::can_spawn(self.role, child.role) || self.spawn.max_depth == Some(0) {
            return false;
        }
        let exact = self.spawn.child_orchestrators.iter().any(|entry| entry == name);
        let delegated = self.spawn.delegation_targets.iter().flatten().any(|entry| entry == name);
        if child.role == AgentRoleId::ChildOrchestrator {
            if !exact || name == ANY_CHILD_ORCHESTRATOR
            {
                return false;
            }
        } else if !delegated || exact {
            return false;
        }
        let may_relay = |tool: &String| {
            GrantDistribution::transferable(tool) && self.spawn.pass_on_tools.contains(tool)
                && matches!(self.role, AgentRoleId::RootOrchestrator | AgentRoleId::ChildOrchestrator)
        };
        // An explicit worker edge plus the parent's admitted surface may
        // cover execution. Own invocation alone can never cover onward relay.
        child.spawn.pass_on_tools.iter().all(may_relay)
            && child.selection.iter().flat_map(|selection| &selection.requires).all(|tool| {
                may_relay(tool) || (GrantDistribution::transferable(tool)
                    && self.permissions.tools.contains(tool))
            })
    }

    /// Check the versioned identity and effective requirements after all
    /// compiler passes, including pruning. A fresh hash alone proves neither.
    #[must_use]
    pub fn has_valid_binding(&self, id: &str) -> bool {
        if let Some(contract) = self.launch_contract {
            let mut required = self.requirements.clone();
            contract.strengthen(&mut required);
            if !contract.valid() || required != self.requirements {
                return false;
            }
        }
        self.id.to_string() == id
            && self.spawn.pass_on_tools.iter().all(|tool| GrantDistribution::transferable(tool))
            && self.id.kind == "agent"
            && u64::from(self.id.major) == self.version.0.major
            && self.permissions.tools.iter().all(|tool| {
                self.tools.admitted.contains(tool) && !self.tools.forbidden.contains(tool)
            })
            && self.selection.iter().flat_map(|selection| &selection.requires)
                .all(|tool| {
                    self.permissions.tools.contains(tool)
                        && tool.strip_prefix("transfer_to_").is_none_or(|target| {
                            !target.is_empty() && target != ANY_CHILD_ORCHESTRATOR
                                && self.spawn.delegation_targets.iter().flatten()
                                    .chain(&self.spawn.child_orchestrators)
                                    .any(|name| name == target)
                        })
                })
    }

    /// The role and persona must also agree at trust boundaries that decode an IR.
    #[must_use]
    pub fn has_valid_persona_role(&self) -> bool {
        self.persona.is_none() || self.role == AgentRoleId::UserInterface
    }

    /// The skill names, resolution order.
    #[must_use]
    pub fn skill_names(&self) -> Vec<String> {
        self.skills.names()
    }

    /// Clamps this IR under `ceiling` (#22 wave 1B).
    ///
    /// # Description
    /// Same rules as [`crate::ExecutableAgentIr::clamped_to`], applied to the
    /// typed IR so the runtime can keep one clamped `AgentIr` per custom
    /// agent (roster) and derive the legacy view from it:
    /// - tools: admitted only if the ceiling admits them, forbidden is the
    ///   union of both sides;
    /// - `spawn.max_depth`, every budget field: the minimum; the effort cap
    ///   the lower level ([`Effort::ALL`] order);
    /// - `spawn.child_orchestrators`: the intersection;
    ///   [`ANY_CHILD_ORCHESTRATOR`] in the ceiling admits every listed name,
    ///   in `self` it survives only if the ceiling has it too;
    /// - `spawn.child_orchestrators_stated`: also set for a user-interface
    ///   agent without a statement if the ceiling stated a list without
    ///   [`ANY_CHILD_ORCHESTRATOR`], so the runtime default cannot exceed it;
    /// - `spawn.pass_on_tools`: only tools the ceiling admits or may pass on
    ///   itself;
    /// - `authority`: the intersection if the ceiling names any capability
    ///   (an empty ceiling makes no statement);
    /// - `lifecycle`: pause and rerun only if both sides allow them,
    ///   `max_attempts` the minimum.
    ///
    /// Identity, instructions, skills, context, return pipeline, models,
    /// `spawn.delegation_targets`, `selection` and the other descriptive
    /// sections stay those of `self`. A tool in `selection.requires` that the
    /// clamp removed therefore stays visible as missing. The permission
    /// manifest is derived again from the clamped sections and the v7
    /// snapshot recomputed.
    #[must_use]
    pub fn clamped_to(&self, ceiling: &AgentIr) -> AgentIr {
        self.clamped_to_with(ceiling, &[])
    }

    /// Like [`Self::clamped_to`], but treats `extra_allowed` as if the
    /// ceiling admitted (and did not forbid) these tools. Never widens
    /// `self`: a tool `self` does not admit or forbids stays out. It does not
    /// admit pass-on tools; see [`Self::clamped_to_with_pass_on`].
    #[must_use]
    pub fn clamped_to_with(&self, ceiling: &AgentIr, extra_allowed: &[&str]) -> AgentIr {
        self.clamped_to_with_pass_on(ceiling, extra_allowed, &[])
    }

    /// Like [`Self::clamped_to_with`], but treats `extra_pass_on` as if the
    /// ceiling could pass these tools on. Never widens `self`: only tools
    /// `self` states in `pass_on_tools` stay.
    #[must_use]
    pub fn clamped_to_with_pass_on(
        &self,
        ceiling: &AgentIr,
        extra_allowed: &[&str],
        extra_pass_on: &[&str],
    ) -> AgentIr {
        let is_extra = |tool: &String| extra_allowed.contains(&tool.as_str());
        let mut forbidden = self.tools.forbidden.clone();
        for tool in &ceiling.tools.forbidden {
            if !forbidden.contains(tool) && !is_extra(tool) {
                forbidden.push(tool.clone());
            }
        }
        let mut admitted: Vec<String> = Vec::new();
        for tool in &self.tools.admitted {
            let allowed = ceiling.tools.admitted.contains(tool) || is_extra(tool);
            if allowed && !forbidden.contains(tool) && !admitted.contains(tool) {
                admitted.push(tool.clone());
            }
        }
        let budget = match (&self.spawn.budget, &ceiling.spawn.budget) {
            (own, None) => own.clone(),
            (None, Some(limit)) => Some(limit.clone()),
            (Some(own), Some(limit)) => Some(Budget {
                max_tokens: min_option(own.max_tokens, limit.max_tokens),
                max_tool_calls: min_option(own.max_tool_calls, limit.max_tool_calls),
                max_wall_secs: min_option(own.max_wall_secs, limit.max_wall_secs),
                effort_cap: lower_effort(own.effort_cap, limit.effort_cap),
            }),
        };
        let child_orchestrators = clamp_child_orchestrators(
            &self.spawn.child_orchestrators,
            &ceiling.spawn.child_orchestrators,
        );
        let child_orchestrators_stated = self.spawn.child_orchestrators_stated
            || (self.role == AgentRoleId::UserInterface
                && ceiling.spawn.child_orchestrators_stated
                && !admits_any_child_orchestrator(&ceiling.spawn.child_orchestrators));
        let pass_on_tools = clamp_pass_on_tools(
            &self.spawn.pass_on_tools,
            &ceiling.tools.admitted,
            &ceiling.spawn.pass_on_tools,
            extra_pass_on,
        );
        let capabilities = if ceiling.authority.capabilities.is_empty() {
            self.authority.capabilities.clone()
        } else {
            let mut kept: Vec<String> = self
                .authority
                .capabilities
                .iter()
                .filter(|capability| ceiling.authority.capabilities.contains(capability))
                .cloned()
                .collect();
            kept.sort();
            kept.dedup();
            kept
        };
        let mut clamped = self.clone();
        clamped.tools = ToolSurface {
            admitted,
            forbidden,
        };
        clamped.spawn.max_depth = min_option(self.spawn.max_depth, ceiling.spawn.max_depth);
        clamped.spawn.budget = budget;
        clamped.spawn.child_orchestrators = child_orchestrators;
        clamped.spawn.child_orchestrators_stated = child_orchestrators_stated;
        clamped.spawn.pass_on_tools = pass_on_tools;
        clamped.authority = Authority { capabilities };
        clamped.lifecycle = Lifecycle {
            allow_pause: self.lifecycle.allow_pause && ceiling.lifecycle.allow_pause,
            allow_rerun: self.lifecycle.allow_rerun && ceiling.lifecycle.allow_rerun,
            max_attempts: min_option(self.lifecycle.max_attempts, ceiling.lifecycle.max_attempts),
        };
        clamped.rederive()
    }

    /// Adds `tools` to the admitted tools unless `self` forbids them.
    ///
    /// # Description
    /// For cross-cutting catalogue tools a custom definition need not list
    /// itself; the caller passes only tools the base role admits, so the
    /// ceiling is never exceeded (mirror of
    /// [`crate::ExecutableAgentIr::with_additional_admitted`]).
    #[must_use]
    pub fn with_additional_admitted(&self, tools: &[&str]) -> AgentIr {
        let mut ir = self.clone();
        for tool in tools {
            let tool = (*tool).to_owned();
            if !ir.tools.admitted.contains(&tool) && !ir.tools.forbidden.contains(&tool) {
                ir.tools.admitted.push(tool);
            }
        }
        ir.rederive()
    }

    /// Caps `spawn.max_depth` at `max_depth` (mirror of
    /// [`crate::ExecutableAgentIr::with_max_depth_at_most`]).
    #[must_use]
    pub fn with_max_depth_at_most(&self, max_depth: u32) -> AgentIr {
        let mut ir = self.clone();
        ir.spawn.max_depth = Some(
            ir.spawn
                .max_depth
                .map_or(max_depth, |own| own.min(max_depth)),
        );
        ir.rederive()
    }

    /// Derives the permission manifest again from the current sections
    /// (keeping the declared network hosts) and recomputes the snapshot.
    fn rederive(mut self) -> AgentIr {
        let hosts = self.permissions.network.hosts.clone();
        self.permissions = crate::lower_v2::derive_permissions(
            &self.tools,
            &self.authority,
            &self.spawn,
            self.models.as_ref(),
            &hosts,
        );
        self.with_snapshot()
    }
}

/// `true` if a `child_orchestrators` list holds [`ANY_CHILD_ORCHESTRATOR`].
pub(crate) fn admits_any_child_orchestrator(names: &[String]) -> bool {
    names.iter().any(|name| name == ANY_CHILD_ORCHESTRATOR)
}

/// The names of `own` that `limit` admits, by name or by
/// [`ANY_CHILD_ORCHESTRATOR`]. The wildcard in `own` survives only if `limit`
/// has it. Shared by the typed and the legacy clamp.
pub(crate) fn clamp_child_orchestrators(own: &[String], limit: &[String]) -> Vec<String> {
    let any = admits_any_child_orchestrator(limit);
    own.iter()
        .filter(|name| any || limit.contains(name))
        .cloned()
        .collect()
}

/// The pass-on tools of `own` that the limit admits itself, may pass on or
/// that are in `extra_pass_on`; without duplicates, in the order of `own`.
/// Shared by the typed and the legacy clamp.
pub(crate) fn clamp_pass_on_tools(
    own: &[String],
    limit_admitted: &[String],
    limit_pass_on: &[String],
    extra_pass_on: &[&str],
) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for tool in own {
        let allowed = limit_admitted.contains(tool)
            || limit_pass_on.contains(tool)
            || extra_pass_on.contains(&tool.as_str());
        if allowed && GrantDistribution::transferable(tool) && !kept.contains(tool) {
            kept.push(tool.clone());
        }
    }
    kept
}

/// Minimum of two optional upper bounds; a missing side is no bound.
fn min_option<T: Ord + Copy>(left: Option<T>, right: Option<T>) -> Option<T> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

/// The lower of two optional effort caps ([`Effort::ALL`] order).
fn lower_effort(own: Option<Effort>, limit: Option<Effort>) -> Option<Effort> {
    let rank = |effort: Effort| {
        Effort::ALL
            .iter()
            .position(|candidate| *candidate == effort)
            .unwrap_or(usize::MAX)
    };
    match (own, limit) {
        (Some(own), Some(limit)) => Some(if rank(own) < rank(limit) { own } else { limit }),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_effort_labels_roundtrip() {
        for effort in Effort::ALL {
            assert_eq!(Effort::parse(effort.as_str()), Some(effort));
        }
        assert_eq!(Effort::parse("High"), None);
        assert_eq!(Effort::parse("ultra"), None);
    }

    #[test]
    fn test_return_contract_labels_roundtrip_and_serde_uses_the_label() {
        for contract in ReturnContract::ALL {
            assert_eq!(ReturnContract::parse(contract.as_str()), Some(contract));
            let json = serde_json::to_string(&contract).unwrap_or_default();
            assert_eq!(json, format!("\"{}\"", contract.as_str()));
        }
        assert_eq!(ReturnContract::parse("harwness.return.nope@1"), None);
        assert!(ReturnContract::SecurityVerdict.is_structured());
        assert!(!ReturnContract::ExecutionSummary.is_structured());
    }

    #[test]
    fn test_interface_labels_roundtrip() {
        for interface in Interface::ALL {
            assert_eq!(Interface::parse(interface.as_str()), Some(interface));
        }
        assert_eq!(Interface::parse("grpc"), None);
    }

    #[test]
    fn test_instructions_hash_is_blake3_of_the_text() {
        let instructions = Instructions::new("hello".to_owned(), Some("system.md".to_owned()));
        assert_eq!(
            instructions.blake3,
            blake3::hash(b"hello").to_hex().to_string()
        );
        assert_ne!(Instructions::none().blake3, instructions.blake3);
    }

    #[test]
    fn android_uses_the_os_reported_by_the_runtime() {
        for triple in ["aarch64-linux-android", "x86_64-linux-android", "arm-linux-androideabi"] {
            assert_eq!(
                TargetSpec::from_triple(triple).map(|target| target.os),
                Some("android".to_owned())
            );
        }
    }

    #[test]
    fn test_target_spec_from_triple() {
        assert_eq!(
            TargetSpec::from_triple("x86_64-unknown-linux-gnu"),
            Some(TargetSpec {
                os: "linux".to_owned(),
                arch: Some("x86_64".to_owned()),
            })
        );
        assert_eq!(
            TargetSpec::from_triple("aarch64-apple-darwin").map(|target| target.label()),
            Some("macos/aarch64".to_owned())
        );
        assert_eq!(
            TargetSpec::from_triple("x86_64-pc-windows-msvc").map(|target| target.os),
            Some("windows".to_owned())
        );
        assert_eq!(TargetSpec::from_triple("x86_64"), None);
    }

    #[test]
    fn test_network_requirement_widest() {
        let hosts = |list: &[&str]| {
            NetworkRequirement::Hosts(list.iter().map(|host| (*host).to_owned()).collect())
        };
        assert_eq!(
            NetworkRequirement::None.widest(&NetworkRequirement::ProxyOnly),
            NetworkRequirement::ProxyOnly
        );
        assert_eq!(
            NetworkRequirement::ProxyOnly.widest(&NetworkRequirement::None),
            NetworkRequirement::ProxyOnly
        );
        assert_eq!(
            NetworkRequirement::ProxyOnly.widest(&hosts(&["a.example"])),
            hosts(&["a.example"])
        );
        assert_eq!(
            hosts(&["b.example", "a.example"]).widest(&hosts(&["a.example", "c.example"])),
            hosts(&["a.example", "b.example", "c.example"])
        );
    }

    #[test]
    fn test_union_child_ors_flags_maxes_levels_and_keeps_own_resources() {
        let parent = ExecutionRequirements {
            resources: ResourceRequirements {
                wall_timeout_secs: Some(60),
                ..ResourceRequirements::default()
            },
            ..ExecutionRequirements::default()
        };
        let child = ExecutionRequirements {
            targets: vec![TargetSpec {
                os: "linux".to_owned(),
                arch: None,
            }],
            process_exec: true,
            filesystem_write: true,
            network: NetworkRequirement::ProxyOnly,
            local_broker: true,
            sandbox: SandboxRequirementLevels {
                filesystem: RequirementLevel::Required,
                network: RequirementLevel::BestEffort,
                ..SandboxRequirementLevels::default()
            },
            resources: ResourceRequirements {
                memory_max_bytes: Some(1 << 20),
                wall_timeout_secs: Some(5),
                ..ResourceRequirements::default()
            },
            kernel: KernelRequirements {
                landlock: true,
                cgroup_v2: true,
                ..KernelRequirements::default()
            },
            ..ExecutionRequirements::default()
        };
        let union = parent.union_child(&child);
        assert!(union.process_exec && union.filesystem_write && !union.host_access);
        assert_eq!(union.targets, child.targets);
        assert_eq!(union.network, NetworkRequirement::ProxyOnly);
        assert!(!union.local_broker);
        assert_eq!(union.sandbox.filesystem, RequirementLevel::Required);
        assert_eq!(union.sandbox.network, RequirementLevel::BestEffort);
        assert_eq!(union.sandbox.no_new_privs, RequirementLevel::NotNeeded);
        assert!(union.kernel.landlock && union.kernel.cgroup_v2);
        assert_eq!(union.resources, parent.resources, "limits stay per agent");
        // Union with the default changes nothing.
        assert_eq!(union.union_child(&ExecutionRequirements::default()), union);
    }

    #[test]
    fn test_requirements_serde_is_snake_case_and_defaults() -> Result<(), serde_json::Error> {
        let requirements = ExecutionRequirements {
            network: NetworkRequirement::Hosts(vec!["docs.rs".to_owned()]),
            sandbox: SandboxRequirementLevels {
                filesystem: RequirementLevel::BestEffort,
                ..SandboxRequirementLevels::default()
            },
            ..ExecutionRequirements::default()
        };
        let json = serde_json::to_string(&requirements)?;
        assert!(
            json.contains(r#""network":{"hosts":["docs.rs"]}"#),
            "{json}"
        );
        assert!(json.contains(r#""filesystem":"best_effort""#), "{json}");
        assert!(json.contains(r#""no_new_privs":"not_needed""#), "{json}");
        let back: ExecutionRequirements = serde_json::from_str(&json)?;
        assert_eq!(back, requirements);
        let proxy = serde_json::to_string(&NetworkRequirement::ProxyOnly)?;
        assert_eq!(proxy, r#""proxy_only""#);
        assert!(serde_json::from_str::<ExecutionRequirements>(r#"{"bogus":1}"#).is_err());
        Ok(())
    }
}
