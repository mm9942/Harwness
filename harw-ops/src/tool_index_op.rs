//! `tool.index` (PL-97 B2, PL-88): the read-only model tool over the tool
//! index, and the shared views behind `harw tool list|describe`.
//!
//! # Surfaces
//! - `tool.index` — read-only model tool without approval
//!   (`model_tool(readonly, approval = "none")`), args `{family?}`. Without
//!   `family` it returns the tool families with their tool counts; with a
//!   family one compact line per tool: name, capability class, first
//!   sentence of the real description, linked skill and the profiles that
//!   register it. The text is the table, `data` the same content as JSON.
//! - `tool.discover` — search admitted tools and expose selected callable schemas.
//! - `tool.describe` — full provider help for one currently active registered tool.
//! - `harw tool list [FAMILY]` and `harw tool describe NAME`
//!   (`harw-cli/src/tool_cmd.rs`) render through [`index_view`] and
//!   [`describe_view`], so the terminal and the model see the same index.
//!
//! # Data
//! [`build_index`] is `ToolIndex::build` over the capability catalog (names,
//! families, providers, classes, profiles) with two derived inputs and
//! nothing maintained by hand here:
//! - the summaries: the first sentence of each tool's real `ToolSpec`
//!   description ([`known_specs`]: the specs of the profile providers,
//!   `harw_registry_defaults::profile::known_tool_specs`, the state-free
//!   composition-root providers, `profile::root_tool_specs`, then the
//!   operation model tools of the registry at hand, then the Harw-DoD
//!   triage operations, which no root registry holds,
//!   [`crate::dod::dod_triage_operations`]). Tools whose specs need runtime
//!   state (`job.*`, the spawn and delegation tools, `matrix.*`, …) have no
//!   summary; a test pins that list;
//! - the tool → skill link (`ToolSkillMap::bundled`: the bundled skill
//!   manifests and the providers' `TOOL_SKILLS`).
//!
//! # Trust boundary
//! The index is read-only over static data of this binary: no workspace read, no network,
//! no session state, no configuration. Auto-approved
//! (`harw_registry_defaults::AUTO_APPROVED_TOOLS`) and without a sandbox
//! right (`tool_permission` is `None`, like `ps`). The index lists every tool
//! this binary knows, not the tools the calling session may use; it grants
//! nothing. Description lookup uses one current session specification supplied
//! by the dispatcher and carries no execution authority.

use std::collections::BTreeMap;
use std::sync::Arc;

use harw_macros::operation;
use harw_operations::adapter::ModelToolAdapter;
use harw_operations::adapter::model_tool::model_tool_schema_for;
use harw_operations::registry::OperationRegistry;
use harw_operations::{OpContext, OpError, OpOutput, Operation};
use harw_registry_defaults::tool_index::{ToolIndex, ToolIndexEntry, ToolSkillMap};
use harw_tools::discovery::ToolDiscoveryResponse;
use harw_tools::{FunctionToolSpec, JsonSchema, ToolName, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Tool name of the model tool.
pub const TOOL_INDEX_TOOL: &str = "tool.index";

/// Arguments of `tool.index`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, harw_macros::OpArgs)]
#[serde(deny_unknown_fields)]
pub struct ToolIndexArgs {
    /// Tool family: the name prefix before the first `.` (e.g. `fs`, `git`, `dod`); omit it for the list of families.
    #[serde(default)]
    pub family: Option<String>,
}

impl harw_operations::FromRawArgs for ToolIndexArgs {
    fn from_raw_args(_tokens: &[String]) -> Result<Self, OpError> {
        Err(OpError::NotAvailable(format!(
            "`{TOOL_INDEX_TOOL}` has no command surface; it is a model tool (use `harw tool list`)"
        )))
    }
}

/// The compact tool index for the model.
#[operation(
    name = "tool.index",
    summary = "Returns the compact tool index of this Harwness build: without `family` the tool families with their tool counts, with `family` one line per tool of that family with its capability class, the first sentence of its description, the skill that explains it and the profiles that register it. The index lists every known tool. Use tool.describe for the full help of an active registered tool.",
    domain = "catalog_config",
    permission = "observer",
    model_tool(readonly, approval = "none")
)]
async fn tool_index(ctx: &OpContext, args: ToolIndexArgs) -> Result<OpOutput, OpError> {
    let operations = ctx.service::<OperationRegistry>();
    let index = build_index(operations);
    let view = index_view(&index, args.family.as_deref()).map_err(OpError::InvalidArguments)?;
    Ok(OpOutput {
        text: view.text,
        data: Some(view.json),
    })
}

/// Arguments of the current registered tool catalog.
#[derive(Debug, Default, Clone, Serialize, Deserialize, harw_macros::OpArgs)]
#[serde(deny_unknown_fields)]
pub struct ToolDiscoverArgs {
    /// Case-insensitive substring of the exact registered name. Omit for all names.
    pub query: Option<String>,
    /// Up to six nonempty name substrings, each at most 128 bytes. Omit query and cursor for a batch.
    pub queries: Option<Vec<String>>,
    /// Continuation returned by a page. Use its original query in the single-query format.
    pub cursor: Option<String>,
    /// Return full help and expose up to six distinct matching schemas in total. Defaults to true.
    pub include_descriptions: Option<bool>,
}

impl harw_operations::FromRawArgs for ToolDiscoverArgs {
    fn from_raw_args(_tokens: &[String]) -> Result<Self, OpError> {
        Err(OpError::NotAvailable(
            "`tool.discover` is available only within a model session".to_owned(),
        ))
    }
}

/// Read-only metadata discovery inside the current admitted provider catalog.
#[operation(
    name = "tool.discover",
    summary = "Use when you need to search admitted tool names by substring, with one query or up to six queries together. By default, described_tools gives full help and exposes the exact callable schemas for up to six distinct matches across the results. Read capabilities for AgentIR requirements, current binding, and remaining authorization gates. Inventory grants no rights. Use include_descriptions=false for names only. Continue each cursor with its original single query. Call tool.describe for another exact name. Access and approval still apply to every tool call.",
    domain = "catalog_config",
    permission = "observer",
    model_tool(readonly, approval = "none")
)]
async fn tool_discover(ctx: &OpContext, _args: ToolDiscoverArgs) -> Result<OpOutput, OpError> {
    let response = ctx.service::<ToolDiscoveryResponse>();
    let encoded = match response {
        Some(ToolDiscoveryResponse::Page(page)) => serde_json::to_string(page),
        Some(ToolDiscoveryResponse::Batch(batch)) => serde_json::to_string(batch),
        Some(ToolDiscoveryResponse::StaleCursor) => {
            return Err(OpError::InvalidArguments(
                "Tool catalog changed. Restart discovery without a cursor.".to_owned(),
            ));
        }
        Some(ToolDiscoveryResponse::InvalidQuery) => {
            return Err(OpError::InvalidArguments(
                "Use one query of at most 128 bytes, or one to six nonempty queries of at most 128 bytes each without query or cursor.".to_owned(),
            ));
        }
        None | Some(ToolDiscoveryResponse::Unavailable) => {
            return Err(OpError::NotAvailable(
                "The current tool catalog is unavailable.".to_owned(),
            ));
        }
    };
    let text = encoded
        .map_err(|_| OpError::Execution("Could not encode discovery results.".to_owned()))?;
    Ok(OpOutput { text, data: None })
}

/// Arguments of `tool.describe`.
#[derive(Debug, Default, Clone, Serialize, Deserialize, harw_macros::OpArgs)]
#[serde(deny_unknown_fields)]
pub struct ToolDescribeArgs {
    /// Exact name of a tool available in the current session.
    pub name: String,
}

impl harw_operations::FromRawArgs for ToolDescribeArgs {
    fn from_raw_args(_tokens: &[String]) -> Result<Self, OpError> {
        Err(OpError::NotAvailable(
            "`tool.describe` has no command surface (use `harw tool describe NAME`)".to_owned(),
        ))
    }
}

/// Full provider-authored help for one active tool.
#[operation(
    name = "tool.describe",
    summary = "Returns full help and exposes the exact callable schema for one active registered tool by name. Use tool.discover to find names. Each tool call still requires its own access and approval.",
    domain = "catalog_config",
    permission = "observer",
    model_tool(readonly, approval = "none")
)]
async fn tool_describe(ctx: &OpContext, args: ToolDescribeArgs) -> Result<OpOutput, OpError> {
    let spec = ctx
        .service::<ToolSpec>()
        .filter(|spec| spec.name() == args.name.as_str())
        .ok_or_else(|| {
            OpError::NotAvailable("No active registered tool with that name.".to_owned())
        })?;
    let text = serde_json::to_string(spec)
        .map_err(|_| OpError::Execution("Could not encode tool help.".to_owned()))?;
    Ok(OpOutput { text, data: None })
}

/// A rendered view: the text form and the JSON form of the same content.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexView {
    /// Text form (the model tool's result, the CLI's text output).
    pub text: String,
    /// JSON form (`data`, the CLI's `--json` output).
    pub json: Value,
}

/// The specs `harw-registry-defaults` builds without session state: the
/// profile providers' (`profile::known_tool_specs`), then the state-free
/// composition-root providers' (`profile::root_tool_specs`).
fn registry_specs() -> impl Iterator<Item = &'static ToolSpec> {
    harw_registry_defaults::profile::known_tool_specs()
        .iter()
        .chain(harw_registry_defaults::profile::root_tool_specs())
}

/// The real specs of every tool the index can describe, by name.
///
/// The registry specs first (the profile providers,
/// `harw_registry_defaults::profile::known_tool_specs`, and the state-free
/// composition-root providers, `profile::root_tool_specs`), then the
/// operation model tools of `operations`, then the Harw-DoD triage
/// operations ([`crate::dod::dod_triage_operations`]; no root registry holds
/// them, PL-100 O8) — description = the operation summary, parameters = the
/// schema the model sees.
#[must_use]
pub fn known_specs(operations: Option<&OperationRegistry>) -> BTreeMap<String, ToolSpec> {
    let mut specs: BTreeMap<String, ToolSpec> = BTreeMap::new();
    for spec in registry_specs() {
        specs
            .entry(spec.name().to_owned())
            .or_insert_with(|| spec.clone());
    }
    for op in operations.into_iter().flat_map(OperationRegistry::iter) {
        insert_operation_spec(&mut specs, op);
    }
    // PL-100 WP1.2: die Triage-Werkzeuge hält keine Wurzel-Registry.
    for op in &crate::dod::dod_triage_operations() {
        insert_operation_spec(&mut specs, op);
    }
    specs
}

/// Inserts the spec of the model tool of `op` into `specs`, unless `op` has
/// no model tool or `specs` already holds a spec of that name.
fn insert_operation_spec(specs: &mut BTreeMap<String, ToolSpec>, op: &Arc<dyn Operation>) {
    let Some(adapter) = ModelToolAdapter::from_operation(Arc::clone(op)) else {
        return;
    };
    let name = adapter.tool_name().to_owned();
    if specs.contains_key(&name) {
        return;
    }
    // Dasselbe Schema, das `ModelToolProvider::tools` dem Modell zeigt.
    let derived = op.meta().args_schema.map(|build_schema| build_schema());
    let spec = ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(name.clone()),
        description: adapter.description().to_owned(),
        parameters: model_tool_schema_for(&name, derived),
        strict: false,
    });
    specs.insert(name, spec);
}

/// The description of one tool: its registry spec, otherwise the summary of
/// an operation model tool in `operations`, otherwise the summary of a
/// Harw-DoD triage operation ([`crate::dod::dod_triage_operations`]: only
/// the `security-*-triage` children mount them, so no root registry, the
/// live one of `tool.index` included, holds them). Builds no schema.
fn description_of(name: &str, operations: Option<&OperationRegistry>) -> Option<String> {
    if let Some(spec) = registry_specs().find(|spec| spec.name() == name) {
        let ToolSpec::Function(function) = spec;
        return Some(function.description.clone());
    }
    let op = match operations.and_then(|operations| operations.find_by_name(name)) {
        Some(op) => Arc::clone(op),
        None => crate::dod::dod_triage_operations()
            .into_iter()
            .find(|op| op.meta().name == name)?,
    };
    ModelToolAdapter::from_operation(op).map(|adapter| adapter.description().to_owned())
}

/// The tool index with summaries and skill links (see the module
/// documentation).
#[must_use]
pub fn build_index(operations: Option<&OperationRegistry>) -> ToolIndex {
    ToolIndex::build(&|name| description_of(name, operations)).with_skills(ToolSkillMap::bundled())
}

/// The operations whose model tools `harw tool` describes outside a
/// session: the base set (`register_all`) plus the gated planning,
/// WorkDriver, intent-cycle and gateway surfaces, as a root session with all
/// of them enabled would carry them.
///
/// The three Harw-DoD triage tools (`dod.finding`, `dod.related`,
/// `dod.labels`) are not among them (PL-100 O8: only the four
/// `security-*-triage` children mount them); [`build_index`],
/// [`known_specs`] and [`describe_view`] describe them from
/// [`crate::dod::dod_triage_operations`] with or without this registry.
/// This registry is a description source; it grants nothing.
#[must_use]
pub fn cli_operations() -> OperationRegistry {
    let config = harw_plan::config::PlanToolConfig::enabled_defaults();
    let mut registry = OperationRegistry::new();
    crate::register_all(&mut registry);
    crate::register_plan_tools(&mut registry, &config);
    crate::register_work_driver_tools(&mut registry, &config);
    crate::register_intent_cycle_tools(&mut registry, &config);
    // Doppelte Registrierung ist hier ausgeschlossen (frische Registry); ein
    // Fehler ließe nur Zusammenfassungen fehlen, nie Rechte entstehen.
    if let Err(error) = crate::gateway_ops::register_gateway(&mut registry) {
        tracing::debug!(%error, "tool_index.gateway_ops_skipped");
    }
    if let Err(error) = crate::gateway_ops::register_gateway_diagnostics(&mut registry) {
        tracing::debug!(%error, "tool_index.gateway_diagnostics_skipped");
    }
    registry
}

/// The JSON form of one index entry.
#[must_use]
pub fn entry_json(entry: &ToolIndexEntry) -> Value {
    json!({
        "name": entry.name,
        "family": entry.family,
        "provider": entry.provider,
        "crate": entry.crate_name,
        "class": entry.class.as_str(),
        "always_available": entry.always_available,
        "profiles": entry.profiles,
        "skill": entry.skill,
        "summary": entry.summary,
    })
}

/// The overview (`family = None`) or the tools of one family.
///
/// # Errors
/// An English message naming the known families when `family` is not one
/// of them (`tool.index` reports it as invalid arguments, `harw tool list`
/// exits with 1).
pub fn index_view(index: &ToolIndex, family: Option<&str>) -> Result<IndexView, String> {
    let family = family.map(str::trim).filter(|family| !family.is_empty());
    match family {
        None => {
            let families = index.families();
            let json = json!({
                "families": families
                    .iter()
                    .map(|(family, tools)| json!({ "family": family, "tools": tools }))
                    .collect::<Vec<_>>(),
                "tools": index.entries().len(),
            });
            Ok(IndexView {
                text: index.render(None),
                json,
            })
        }
        Some(family) => {
            let rows = index.family(family);
            if rows.is_empty() {
                let known: Vec<&str> = index.families().iter().map(|&(name, _)| name).collect();
                return Err(format!(
                    "unknown tool family {family:?}; known families: {}",
                    known.join(", ")
                ));
            }
            let json = json!({
                "family": family,
                "tools": rows.iter().map(|entry| entry_json(entry)).collect::<Vec<_>>(),
            });
            Ok(IndexView {
                text: index.render(Some(family)),
                json,
            })
        }
    }
}

/// How the default approval policy (`DefaultApprovalPolicy`) treats a call
/// of `name`, per approval mode: `full` never asks, `ask` confirms every
/// call, `auto` (the default) follows the static lists.
fn approval_label(name: &str) -> &'static str {
    if harw_registry_defaults::ALWAYS_ASK_TOOLS.contains(&name) {
        "always asks in `ask` and `auto` mode, even with an allow rule (`full` mode never asks)"
    } else if harw_registry_defaults::AUTO_APPROVED_TOOLS.contains(&name) {
        "auto-approved in `auto` mode (the default) and `full` mode (`ask` mode still asks)"
    } else {
        "asks unless an allow rule, the `auto` mode pre-filter or `full` mode approves it"
    }
}

/// The type of a parameter schema (`string`, `integer|null`, ...), spelled
/// as its JSON Schema `type` value.
fn type_label(schema: &JsonSchema) -> String {
    if let Some(kind) = &schema.schema_type {
        // Die Schreibweise des Schemas (`serde`), nicht die `Debug`-Ausgabe.
        return match serde_json::to_value(kind) {
            Ok(Value::String(spelled)) => spelled,
            _ => "any".to_owned(),
        };
    }
    match &schema.any_of {
        Some(variants) if !variants.is_empty() => variants
            .iter()
            .map(type_label)
            .collect::<Vec<_>>()
            .join("|"),
        _ => "any".to_owned(),
    }
}

/// Everything about one tool: its index entry (if the catalog names it),
/// its approval treatment, its full description and its parameters (if its
/// spec is known). `None` when neither the catalog nor a spec knows `name`.
#[must_use]
pub fn describe_view(name: &str, operations: Option<&OperationRegistry>) -> Option<IndexView> {
    use std::fmt::Write as _;

    let name = name.trim();
    let index = build_index(operations);
    let entry = index.get(name);
    let specs = known_specs(operations);
    let function = specs.get(name).map(|spec| {
        let ToolSpec::Function(function) = spec;
        function
    });
    if entry.is_none() && function.is_none() {
        return None;
    }

    let mut text = String::new();
    let _ = writeln!(text, "{name}");
    if let Some(entry) = entry {
        let _ = writeln!(text, "  family:    {}", entry.family);
        let _ = writeln!(
            text,
            "  provider:  {} ({})",
            entry.provider, entry.crate_name
        );
        let _ = writeln!(text, "  class:     {}", entry.class.as_str());
        let profiles = if entry.always_available {
            "always available".to_owned()
        } else if harw_registry_defaults::profile::DOD_TRIAGE_TOOLS.contains(&name) {
            // PL-100 O8: nie in einer Wurzel-Sitzung, nur im Triage-Kind.
            "none (mounted only for the security-*-triage child roles)".to_owned()
        } else if entry.profiles.is_empty() {
            "none (added by the composition root)".to_owned()
        } else {
            entry.profiles.join(", ")
        };
        let _ = writeln!(text, "  profiles:  {profiles}");
        let _ = writeln!(
            text,
            "  skill:     {}",
            entry.skill.as_deref().unwrap_or("-")
        );
    }
    let approval = approval_label(name);
    let _ = writeln!(text, "  approval:  {approval}");

    let mut parameters: Vec<Value> = Vec::new();
    if let Some(function) = function {
        let _ = write!(text, "\n{}\n", function.description.trim());
        let required = function.parameters.required.clone().unwrap_or_default();
        let properties = function.parameters.properties.clone().unwrap_or_default();
        if !properties.is_empty() {
            text.push_str("\nParameters:\n");
        }
        for (field, schema) in &properties {
            let kind = type_label(schema);
            let is_required = required.contains(field);
            let description = schema.description.as_deref().unwrap_or("").trim();
            let _ = writeln!(
                text,
                "  {field} ({kind}{}): {description}",
                if is_required { ", required" } else { "" }
            );
            parameters.push(json!({
                "name": field,
                "type": kind,
                "required": is_required,
                "description": schema.description,
            }));
        }
    }

    let json = json!({
        "name": name,
        "entry": entry.map(entry_json),
        "approval": approval,
        "description": function.map(|function| function.description.clone()),
        "parameters": parameters,
        "schema": function.and_then(|function| serde_json::to_value(&function.parameters).ok()),
    });
    Some(IndexView {
        text: text.trim_end().to_owned(),
        json,
    })
}

#[cfg(test)]
mod tests {
    use harw_operations::context::ServiceMap;
    use harw_operations::{ApprovalPolicy, OpInput, Operation, PermissionTier, Surface};
    use harw_registry_defaults::capability_catalog::CapabilityClass;

    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    fn ctx_err(context: &'static str) -> impl FnOnce(OpError) -> TestError {
        move |error| TestError::Unexpected(format!("{context}: {error:?}"))
    }

    async fn call(context: &OpContext, args: Value) -> Result<OpOutput, OpError> {
        ToolIndexOperation
            .run(context, OpInput::model_tool(args))
            .await
    }

    fn context_with_operations() -> TestResult<OpContext> {
        let mut services = ServiceMap::new();
        // Wie die Laufzeit: die Registry selbst (nicht im `Arc`), siehe `/help`.
        services.insert(cli_operations());
        crate::knowledge_test_support::op_context(services)
    }

    #[test]
    fn tool_index_is_one_read_only_auto_approved_model_tool() {
        let meta = ToolIndexOperation.meta();
        assert_eq!(meta.name, TOOL_INDEX_TOOL);
        assert_eq!(meta.permission, PermissionTier::Observer);
        assert_eq!(
            meta.surfaces,
            vec![Surface::ModelTool {
                readonly: true,
                approval: ApprovalPolicy::None,
            }]
        );
        assert!(meta.summary.len() >= 60, "{}", meta.summary);
    }

    /// Rechte-Parität: Operation, Allowlist, Rechtetabelle und Katalog sagen
    /// dasselbe — lesend, ohne Rückfrage, ohne Sandbox-Recht, `Meta`-Zeile.
    #[test]
    fn tool_index_permission_parity_with_the_registry_defaults() {
        assert_eq!(
            harw_registry_defaults::profile::TOOL_INDEX_TOOLS,
            [
                TOOL_INDEX_TOOL,
                harw_tools::spec::TOOL_DESCRIBE_NAME,
                harw_tools::discovery::TOOL_DISCOVER_NAME,
            ]
        );
        assert!(harw_registry_defaults::AUTO_APPROVED_TOOLS.contains(&TOOL_INDEX_TOOL));
        assert!(!harw_registry_defaults::ALWAYS_ASK_TOOLS.contains(&TOOL_INDEX_TOOL));
        assert!(
            !harw_registry_defaults::DefaultApprovalPolicy::requires_explicit_approval(
                &harw_extension_api::ToolCall {
                    id: Default::default(),
                    name: harw_extension_api::ToolName::new(TOOL_INDEX_TOOL),
                    arguments: Default::default(),
                }
            )
        );
        assert_eq!(
            harw_registry_defaults::authority::tool_permission(TOOL_INDEX_TOOL),
            None
        );
        assert_eq!(
            harw_registry_defaults::authority::tool_permission(TOOL_INDEX_TOOL),
            harw_registry_defaults::authority::tool_permission("ps")
        );
        assert_eq!(
            harw_registry_defaults::capability_catalog::lookup(TOOL_INDEX_TOOL)
                .map(|entry| entry.class),
            Some(CapabilityClass::Meta)
        );
        let mut registry = OperationRegistry::new();
        crate::register_all(&mut registry);
        assert!(registry.find_by_name(TOOL_INDEX_TOOL).is_some());
    }

    #[test]
    fn tool_index_args_schema_round_trips() -> TestResult {
        let args: ToolIndexArgs =
            serde_json::from_value(json!({ "family": "dod" })).map_err(ctx("args parse"))?;
        assert_eq!(args.family.as_deref(), Some("dod"));
        let back = serde_json::to_value(&args).map_err(ctx("args encode"))?;
        assert_eq!(back, json!({ "family": "dod" }));
        assert!(serde_json::from_value::<ToolIndexArgs>(json!({ "nope": 1 })).is_err());
        let schema = <ToolIndexArgs as harw_operations::OpArgsSchema>::json_schema();
        let family = schema
            .properties
            .as_ref()
            .and_then(|properties| properties.get("family"))
            .ok_or(TestError::Missing("family property"))?;
        assert!(
            family
                .description
                .as_deref()
                .is_some_and(|text| text.contains("prefix"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn tool_index_without_family_lists_the_families_with_counts() -> TestResult {
        let context = context_with_operations()?;
        let output = call(&context, json!({}))
            .await
            .map_err(ctx_err("overview"))?;
        assert!(output.text.starts_with("Tool families"), "{}", output.text);
        // PL-100 WP1.2: drei lesende Root-Werkzeuge plus drei Triage-Werkzeuge.
        assert!(output.text.contains("\n- dod (6)\n"), "{}", output.text);
        assert!(output.text.contains("\n- fs ("), "{}", output.text);
        let data = output.data.ok_or(TestError::Missing("data"))?;
        let families = data
            .get("families")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("families"))?;
        assert!(
            families.iter().any(|family| {
                family.get("family") == Some(&json!("dod"))
                    && family.get("tools") == Some(&json!(6))
            }),
            "{families:?}"
        );
        Ok(())
    }

    /// PL-97 B2 (Plan-Test): `tool.index` für `family = "dod"`; seit
    /// PL-100 WP1.2 mit den drei Triage-Werkzeugen, die nur die
    /// `security-*-triage`-Kinder tragen (der Index listet jedes bekannte
    /// Werkzeug).
    #[tokio::test]
    async fn tool_index_for_family_dod_lists_the_read_and_triage_tools() -> TestResult {
        let context = context_with_operations()?;
        let output = call(&context, json!({ "family": "dod" }))
            .await
            .map_err(ctx_err("dod family"))?;
        let lines: Vec<&str> = output.text.lines().collect();
        assert_eq!(lines.len(), 6, "{}", output.text);
        for (line, (tool, start)) in lines.iter().zip([
            ("dod.finding", "Returns one Harw-DoD finding"),
            ("dod.findings", "Lists recent Harw-DoD findings"),
            ("dod.labels", "Returns the human labels"),
            ("dod.related", "Lists the Harw-DoD findings"),
            ("dod.sensors", "Read-only"),
            ("dod.status", "Read-only"),
        ]) {
            assert!(
                line.starts_with(&format!("{tool} [meta] {start}")),
                "{line}"
            );
        }
        let data = output.data.ok_or(TestError::Missing("data"))?;
        assert_eq!(data.get("family"), Some(&json!("dod")));
        let tools = data
            .get("tools")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("tools"))?;
        assert_eq!(tools.len(), 6);
        assert!(
            tools.iter().all(|tool| {
                tool.get("provider") == Some(&json!("dod"))
                    && tool.get("class") == Some(&json!("meta"))
                    && tool
                        .get("summary")
                        .and_then(Value::as_str)
                        .is_some_and(|summary| !summary.is_empty())
            }),
            "{tools:?}"
        );
        // Kein Registry-Profil registriert ein `dod.*` (Wurzel: Operationen,
        // Kinder: rollengebundener Provider).
        assert!(
            tools.iter().all(|tool| tool
                .get("profiles")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)),
            "{tools:?}"
        );
        Ok(())
    }

    /// PL-100 WP1.2: `tool.describe` der Triage-Werkzeuge zeigt ihre echte
    /// Beschreibung, die Auto-Freigabe und die dokumentierten Argumente.
    #[test]
    fn describe_shows_the_triage_tools_with_their_arguments() -> TestResult {
        let operations = cli_operations();
        for (tool, argument) in [
            ("dod.finding", "id (string, required)"),
            ("dod.related", "dedup_key ("),
            ("dod.labels", "dedup_key (string, required)"),
        ] {
            let view =
                describe_view(tool, Some(&operations)).ok_or(TestError::Missing("triage tool"))?;
            assert!(
                view.text.contains("  approval:  auto-approved"),
                "{}",
                view.text
            );
            assert!(view.text.contains(argument), "{tool}: {}", view.text);
            assert!(
                view.text.contains(
                    "  profiles:  none (mounted only for the security-*-triage child roles)"
                ),
                "{tool}: {}",
                view.text
            );
            assert!(
                !view.text.contains("added by the composition root"),
                "{tool}: {}",
                view.text
            );
            assert_eq!(
                view.json.pointer("/entry/class"),
                Some(&json!("meta")),
                "{tool}"
            );
        }
        // Die lesenden `dod.*` stellt dagegen die Wurzel bereit.
        let status = describe_view("dod.status", Some(&operations))
            .ok_or(TestError::Missing("dod.status"))?;
        assert!(
            status.text.contains("none (added by the composition root)"),
            "{}",
            status.text
        );
        let related = describe_view("dod.related", Some(&operations))
            .ok_or(TestError::Missing("dod.related"))?;
        for argument in ["cgroup_kid (", "hours ("] {
            assert!(related.text.contains(argument), "{}", related.text);
        }
        Ok(())
    }

    /// PL-100 WP1.2: the `tool.index` of a live root session builds over the
    /// session's own registry (`register_all`, plus whatever the root adds),
    /// which never holds the triage tools; their summaries, specs and
    /// descriptions still come from `dod::dod_triage_operations`.
    #[tokio::test]
    async fn tool_index_of_a_root_session_describes_the_triage_tools() -> TestResult {
        let mut root = OperationRegistry::new();
        crate::register_all(&mut root);
        let index = build_index(Some(&root));
        let bare = build_index(None);
        let specs = known_specs(Some(&root));
        for tool in harw_registry_defaults::profile::DOD_TRIAGE_TOOLS {
            assert!(
                root.find_by_name(tool).is_none(),
                "{tool} must not reach a root session"
            );
            for (what, index) in [("root", &index), ("bare", &bare)] {
                assert!(
                    index.get(tool).is_some_and(|entry| entry
                        .summary
                        .as_deref()
                        .is_some_and(|summary| !summary.is_empty())),
                    "{what}: {tool} has no summary"
                );
            }
            assert!(specs.contains_key(*tool), "{tool} has no spec");
            let view = describe_view(tool, Some(&root)).ok_or(TestError::Missing("triage tool"))?;
            assert!(
                view.json.get("description").is_some_and(Value::is_string),
                "{tool}: {}",
                view.text
            );
            assert!(
                view.text.contains("mounted only for the security-*-triage"),
                "{tool}: {}",
                view.text
            );
        }

        let mut services = ServiceMap::new();
        services.insert(root);
        let context = crate::knowledge_test_support::op_context(services)?;
        let output = call(&context, json!({ "family": "dod" }))
            .await
            .map_err(ctx_err("dod family of a root session"))?;
        let data = output.data.ok_or(TestError::Missing("data"))?;
        let tools = data
            .get("tools")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("tools"))?;
        assert_eq!(tools.len(), 6, "{tools:?}");
        assert!(
            tools.iter().all(|tool| tool
                .get("summary")
                .and_then(Value::as_str)
                .is_some_and(|summary| !summary.is_empty())),
            "{tools:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn tool_index_family_shows_skill_links_and_profiles() -> TestResult {
        let context = context_with_operations()?;
        let output = call(&context, json!({ "family": "sys" }))
            .await
            .map_err(ctx_err("sys family"))?;
        let ps = output
            .text
            .lines()
            .find(|line| line.starts_with("sys.ps ["))
            .ok_or(TestError::Missing("sys.ps line"))?;
        assert!(ps.contains("skill: sys-tools"), "{ps}");
        assert!(ps.contains("profiles: full"), "{ps}");
        Ok(())
    }

    #[tokio::test]
    async fn tool_index_rejects_an_unknown_family_with_the_known_ones() -> TestResult {
        let context = context_with_operations()?;
        match call(&context, json!({ "family": "nope" })).await {
            Err(OpError::InvalidArguments(message)) => {
                assert!(message.contains("unknown tool family"), "{message}");
                assert!(
                    message.contains("dod") && message.contains("fs"),
                    "{message}"
                );
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "expected invalid arguments, got {other:?}"
                )));
            }
        }
        assert!(call(&context, json!({ "family": 3 })).await.is_err());
        Ok(())
    }

    #[test]
    fn summaries_come_from_the_real_specs() -> TestResult {
        let operations = cli_operations();
        let index = build_index(Some(&operations));
        let read = index.get("fs.read").ok_or(TestError::Missing("fs.read"))?;
        let spec = harw_registry_defaults::profile::known_tool_specs()
            .iter()
            .find(|spec| spec.name() == "fs.read")
            .ok_or(TestError::Missing("fs.read spec"))?;
        let ToolSpec::Function(function) = spec;
        assert_eq!(
            read.summary.as_deref(),
            Some(
                harw_registry_defaults::tool_index::first_sentence(&function.description).as_str()
            )
        );
        let status = index
            .get("dod.status")
            .ok_or(TestError::Missing("dod.status"))?;
        assert!(
            status
                .summary
                .as_deref()
                .is_some_and(|summary| summary.starts_with("Read-only Harw-DoD posture"))
        );
        // Ohne Operations-Registry fehlen nur die Zusammenfassungen der
        // Operationswerkzeuge — außer den Triage-Werkzeugen, die keine
        // Wurzel-Registry hält (PL-100 WP1.2).
        let bare = build_index(None);
        assert!(
            bare.get("dod.status")
                .is_some_and(|entry| entry.summary.is_none())
        );
        assert_eq!(
            bare.get("dod.finding").map(|entry| &entry.summary),
            index.get("dod.finding").map(|entry| &entry.summary)
        );
        assert_eq!(
            bare.get("fs.read").map(|entry| &entry.summary),
            Some(&read.summary)
        );
        Ok(())
    }

    /// Ausnahmen des Registry-Lints unter den Operations-Modellwerkzeugen:
    /// `(Werkzeug, Grund)`. Die Regel selbst
    /// (`harw_registry_defaults::tool_index::lint_tool_spec`) gilt
    /// unverändert; ein veralteter Eintrag lässt den Test fehlschlagen.
    const OPERATION_LINT_ALLOWLIST: &[(&str, &str)] = &[
        (
            "status",
            "41 characters (\"Zeigt aktuellen Session- und Turn-Status.\"); summary in \
             harw-ops/src/status.rs, outside PL-97 B2; lengthen it there",
        ),
        (
            "stop",
            "43 characters; summary in harw-ops/src/stop.rs, outside PL-97 B2; lengthen it \
             there",
        ),
        (
            "ps",
            "44 characters; summary in harw-ops/src/ps.rs, outside PL-97 B2; lengthen it there",
        ),
        (
            "diff",
            "44 characters (\"Zeigt den aktuellen git-Diff des Workspaces.\"); summary in \
             harw-ops/src/diff.rs, outside PL-97 B2; lengthen it there",
        ),
        (
            "dod.status",
            "starts with the qualifier \"Read-only\" (PL-97 D3, harw-ops/src/dod.rs); reword to \
             a leading verb there",
        ),
        (
            "dod.sensors",
            "starts with the qualifier \"Read-only\" (PL-97 D3, harw-ops/src/dod.rs); reword to \
             a leading verb there",
        ),
        (
            "gateway.health",
            "starts with the noun \"Diagnose\" (harw-ops/src/gateway_ops.rs), outside PL-97 B2",
        ),
        (
            "goal",
            "starts with \"Ziel verwalten\" (noun plus infinitive, the planning goal \
             operation), outside PL-97 B2",
        ),
        (
            "plan",
            "starts with \"Plan verwalten\" (noun plus infinitive, the planning operation), \
             outside PL-97 B2",
        ),
        (
            "intent_cycle.start",
            "argument fields `acceptance` and `read_targets` have no description \
             (harw-ops/src/intent_cycle.rs, PL-90), outside PL-97 B2",
        ),
    ];

    /// PL-97 B2, PL-88 (4): dieselbe Regel wie
    /// `harw-registry-defaults/tests/tool_registry_lint.rs`, hier über jedes
    /// Operations-Modellwerkzeug der Grundausstattung samt der gegateten
    /// Flächen (`cli_operations`, wie eine Wurzel mit allen Flächen sie
    /// trägt) — die Werkzeuge, die `harw-registry-defaults` nicht sieht.
    #[test]
    fn every_operation_model_tool_documents_itself_and_its_arguments() -> TestResult {
        let registry: std::collections::BTreeSet<&str> =
            registry_specs().map(ToolSpec::name).collect();
        let operations = cli_operations();
        let specs = known_specs(Some(&operations));
        let model_tools: Vec<&ToolSpec> = specs
            .values()
            .filter(|spec| !registry.contains(spec.name()))
            .collect();
        for expected in [
            TOOL_INDEX_TOOL,
            harw_tools::spec::TOOL_DESCRIBE_NAME,
            "dod.status",
            "ps",
            "status",
            "stop",
            "diff",
        ] {
            if !model_tools.iter().any(|spec| spec.name() == expected) {
                return Err(TestError::Unexpected(format!(
                    "{expected} is not linted: {:?}",
                    model_tools
                        .iter()
                        .map(|spec| spec.name())
                        .collect::<Vec<_>>()
                )));
            }
        }
        let problems = harw_registry_defaults::tool_index::lint_report(
            model_tools.iter().copied(),
            OPERATION_LINT_ALLOWLIST,
        );
        if !problems.is_empty() {
            return Err(TestError::Unexpected(format!(
                "operation model tools violate the registry lint (description >= {} chars \
                 starting with `Use when` or a verb, every argument documented; allowlist \
                 entries must be current and give a reason): {problems:#?}",
                harw_registry_defaults::tool_index::MIN_TOOL_DESCRIPTION_CHARS
            )));
        }
        Ok(())
    }

    /// Grund: die Spezifikation braucht eine `JobManager`-Instanz, die beim
    /// Bau ihr Zustandsverzeichnis anlegt; `harw-tool-job` bietet keine
    /// zustandsfreie Spezifikationsfunktion.
    const NEEDS_JOB_MANAGER: &str = "spec needs a JobManager, which creates its state \
        directory when built; harw-tool-job exposes no state-free spec function";
    /// Grund: Werkzeug der Laufzeit (`harw-runtime`), gebaut über
    /// Agentenbaum, Spawner oder Sitzungszustand.
    const RUNTIME_TOOL: &str = "built by harw-runtime over the agent tree, the spawner or \
        the session state; no spec without a running assembly";
    /// Grund: Katalogzeile ohne Registrierung (PL-97 B4, offen).
    const UNREGISTERED_CARGO: &str = "catalog row of a cargo.* tool no profile registers yet \
        (PL-97 B4 deferred); CargoToolProvider is not built for it";

    /// Grund: Plan-Werkzeug über der Plan-Sitzung der Laufzeit.
    const PLAN_SESSION: &str = "harw-tool-plan provider over the runtime's plan session \
        (plan mode); no spec without it";
    /// Grund: Provider über der Host-Freigabe- bzw. Container-Verdrahtung.
    const HOST_WIRING: &str = "provider over the session's host-permit or container wiring \
        (harw-runtime); no state-free spec";
    /// Grund: Werkzeuge für andere Hosts brauchen die Verbindung der Plattform.
    const REMOTE_FOLDER: &str =
        "provider over the remote folder the user selected (harw-local-host); no state-free spec";
    const HOSTS_WIRING: &str = "provider over the platform's HostFiles (phone core or SDK); \
        no state-free spec";
    /// Grund: der Browser-Provider entsteht nur in der Composition-Root.
    const BROWSER_FEATURE: &str = "the composition root builds the browser provider from the \
        `[browser]` config over a Firefox host (feature `browser`); no state-free spec";

    /// Index-Einträge ohne Kurzbeschreibung: `(Werkzeug, Grund)`.
    const WITHOUT_SUMMARY: &[(&str, &str)] = &[
        ("job.start", NEEDS_JOB_MANAGER),
        ("job.status", NEEDS_JOB_MANAGER),
        ("job.logs", NEEDS_JOB_MANAGER),
        ("job.stop", NEEDS_JOB_MANAGER),
        ("job.list", NEEDS_JOB_MANAGER),
        // PL-100 §3.5: Katalogzeilen von `job.suspend`/`job.resume`.
        ("job.suspend", NEEDS_JOB_MANAGER),
        ("job.resume", NEEDS_JOB_MANAGER),
        ("cargo.check", UNREGISTERED_CARGO),
        ("cargo.build", UNREGISTERED_CARGO),
        ("cargo.clippy", UNREGISTERED_CARGO),
        ("cargo.test", UNREGISTERED_CARGO),
        ("cargo.fmt_check", UNREGISTERED_CARGO),
        ("cargo.tree", UNREGISTERED_CARGO),
        ("cargo.doc", UNREGISTERED_CARGO),
        ("cargo.metadata", UNREGISTERED_CARGO),
        ("delegate_wave", RUNTIME_TOOL),
        ("agents.catalog", RUNTIME_TOOL),
        ("agents.delegate", RUNTIME_TOOL),
        ("agent.status", RUNTIME_TOOL),
        ("agent.result", RUNTIME_TOOL),
        ("agent.message", RUNTIME_TOOL),
        ("agent.cancel", RUNTIME_TOOL),
        ("agent.grant", RUNTIME_TOOL),
        ("hosts.list", HOSTS_WIRING),
        ("hosts.find", HOSTS_WIRING),
        ("hosts.read", HOSTS_WIRING),
        ("hosts.status", HOSTS_WIRING),
        ("hosts.edit", HOSTS_WIRING),
        ("hosts.write", HOSTS_WIRING),
        ("hosts.manage", HOSTS_WIRING),
        ("hosts.purge", HOSTS_WIRING),
        ("hosts.copy", HOSTS_WIRING),
        ("hosts.run", HOSTS_WIRING),
        ("remote_workspace.read", REMOTE_FOLDER),
        ("remote_workspace.list", REMOTE_FOLDER),
        ("agent.revoke_grant", RUNTIME_TOOL),
        ("parent.message", RUNTIME_TOOL),
        ("work_driver.report", RUNTIME_TOOL),
        ("matrix.draft_scenario", RUNTIME_TOOL),
        ("matrix.status", RUNTIME_TOOL),
        ("matrix.add_fact", RUNTIME_TOOL),
        ("matrix.start", RUNTIME_TOOL),
        ("matrix.run", RUNTIME_TOOL),
        ("matrix.finish", RUNTIME_TOOL),
        ("plan.write", PLAN_SESSION),
        ("plan.exit", PLAN_SESSION),
        ("plan.enter", PLAN_SESSION),
        ("ask_user", PLAN_SESSION),
        ("host.sudo_exec", HOST_WIRING),
        ("container.images", HOST_WIRING),
        ("container.run", HOST_WIRING),
        (
            "agents.build",
            "AgentBuildToolProvider runs over the job wiring of a session \
             (agent_definition_tools::agent_build_provider_for); no state-free spec",
        ),
        (
            "intent_cycle",
            "command surface only (`/cycle`, no model tool); the model tools are \
             intent_cycle.start/status/stop/list",
        ),
        ("browser.open", BROWSER_FEATURE),
        ("browser.observe", BROWSER_FEATURE),
        ("browser.find", BROWSER_FEATURE),
        ("browser.act", BROWSER_FEATURE),
        ("browser.wait", BROWSER_FEATURE),
        ("browser.events", BROWSER_FEATURE),
        ("browser.close", BROWSER_FEATURE),
    ];

    /// PL-97 B2: jeder Index-Eintrag hat eine Kurzbeschreibung aus der echten
    /// Spezifikation — außer den Werkzeugen in [`WITHOUT_SUMMARY`], deren
    /// Spezifikation Laufzeitzustand braucht.
    #[test]
    fn every_index_entry_has_a_summary_except_the_listed_runtime_tools() -> TestResult {
        let operations = cli_operations();
        let index = build_index(Some(&operations));
        let missing: Vec<&str> = index
            .entries()
            .iter()
            .filter(|entry| entry.summary.is_none())
            .map(|entry| entry.name)
            .collect();
        let unexpected: Vec<&str> = missing
            .iter()
            .copied()
            .filter(|name| !WITHOUT_SUMMARY.iter().any(|(tool, _)| tool == name))
            .collect();
        let stale: Vec<&str> = WITHOUT_SUMMARY
            .iter()
            .map(|(tool, _)| *tool)
            .filter(|tool| !missing.contains(tool))
            .collect();
        if !unexpected.is_empty() || !stale.is_empty() {
            return Err(TestError::Unexpected(format!(
                "index entries without a summary: unexpected {unexpected:?}, stale exceptions \
                 {stale:?}"
            )));
        }
        for (tool, reason) in WITHOUT_SUMMARY {
            if reason.trim().len() < 10 {
                return Err(TestError::Unexpected(format!("{tool}: no reason")));
            }
        }
        // Die zustandslosen Wurzel-Werkzeuge haben jetzt eine.
        for tool in [
            "skills.search",
            "skills.load",
            "palace.search",
            "memory.recall",
        ] {
            if index.get(tool).is_none_or(|entry| entry.summary.is_none()) {
                return Err(TestError::Unexpected(format!("{tool}: no summary")));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn model_describe_returns_only_the_full_active_snapshot() -> TestResult {
        let operations = cli_operations();
        let spec = known_specs(Some(&operations))
            .remove("fs.read")
            .ok_or(TestError::Missing("registered fs.read spec"))?;
        let mut services = ServiceMap::new();
        services.insert(spec.clone());
        services.insert(operations);
        let context = crate::knowledge_test_support::op_context(services)?;
        let result = ToolDescribeOperation
            .run(&context, OpInput::model_tool(json!({"name": "fs.read"})))
            .await
            .map_err(ctx("describe active fs.read"))?;
        assert_eq!(
            result.text,
            serde_json::to_string(&spec).map_err(ctx("encode original spec"))?
        );

        for name in ["dod.related", "no.such_tool"] {
            let result = ToolDescribeOperation
                .run(&context, OpInput::model_tool(json!({"name": name})))
                .await;
            assert!(
                matches!(result, Err(OpError::NotAvailable(_))),
                "{name}: {result:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn describe_shows_entry_approval_description_and_parameters() -> TestResult {
        let operations = cli_operations();
        let view =
            describe_view("fs.read", Some(&operations)).ok_or(TestError::Missing("fs.read"))?;
        assert!(
            view.text.starts_with("fs.read\n  family:    fs\n"),
            "{}",
            view.text
        );
        assert!(
            view.text.contains("  approval:  auto-approved"),
            "{}",
            view.text
        );
        assert!(view.text.contains("\nParameters:\n  "), "{}", view.text);
        assert!(view.text.contains("path ("), "{}", view.text);
        assert_eq!(view.json["entry"]["class"], "read");
        assert!(
            view.json["description"]
                .as_str()
                .is_some_and(|text| text.len() > 60)
        );
        let parameters = view.json["parameters"]
            .as_array()
            .ok_or(TestError::Missing("parameters"))?;
        assert!(
            parameters
                .iter()
                .any(|parameter| parameter["name"] == "path" && parameter["required"] == true)
        );

        let index_tool = describe_view(TOOL_INDEX_TOOL, Some(&operations))
            .ok_or(TestError::Missing("tool.index"))?;
        assert!(
            index_tool.text.contains("family (string"),
            "{}",
            index_tool.text
        );

        let shell =
            describe_view("shell.exec", Some(&operations)).ok_or(TestError::Missing("shell"))?;
        assert!(!shell.text.contains("auto-approved"), "{}", shell.text);
        assert!(describe_view("no.such_tool", Some(&operations)).is_none());
        Ok(())
    }
}
