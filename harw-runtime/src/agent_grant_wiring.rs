//! Montage der Werkzeuge `agent.grant` und `agent.revoke_grant` (befristete
//! Weitergaberechte, PR 180, Plan 27).
//!
//! # Beschreibung
//! `agent.grant` gibt einem **laufenden** Orchestrator im eigenen Baum ein
//! Recht, das er eine Zeit lang weitergeben, aber nie selbst nutzen darf.
//! `agent.revoke_grant` nimmt es zurück oder lehnt eine offene Bitte ab.
//!
//! Beide sind echte [`ToolExecutor`]en und keine Operationen: ein `OpContext`
//! kennt die Aufrufkennung nicht, und genau unter ihr liegt die geprüfte Bitte
//! bereit.
//!
//! # Wer entscheidet
//! Der Turn-Loop lässt den Spawner jede Bitte prüfen
//! ([`harw_extension_api::AgentSpawner::review_grant`]), **bevor** er fragt,
//! und nur er meldet die Antwort der Nutzerin. Der Executor aktiviert danach
//! allein die bereitgelegte Bitte; er liest die Argumente nicht noch einmal
//! und kann keine Zustimmung behaupten. Ohne Prüfung und ohne Zustimmung (oder
//! vollen Modus) lehnt der Spawner ab.
//!
//! # Wo montiert
//! Nur an der Wurzel der Hauptassistentin (`assembly.rs`, Schritt 12), nie in
//! einer Kind-Registry.
//!
//! # Nebenläufigkeit
//! Beide Aufrufe laufen ohne `await` und ohne gehaltene Sperre zu Ende: der
//! Turn-Loop verwirft eine nicht aktivierte Bitte direkt nach dem Aufruf.
//! Keines der Werkzeuge ist parallelsicher.

use std::collections::BTreeMap;
use std::sync::Arc;

use harw_core::GrantRevocation;
use harw_core::child_controller::ManagedAgentSpawner;
use harw_extension_api::{
    GrantSummary, ToolCall, ToolExecutionContext, ToolExecutor, ToolExecutorFuture, ToolName,
    ToolOutput, ToolProvider, ToolSpec,
};
use harw_tools::args::parse_args;
use harw_tools::schema_helpers::{object_schema, property, string_property};
use harw_tools::{FunctionToolSpec, JsonSchema, JsonSchemaType};
use serde::Deserialize;

/// Name des Werkzeugs, das ein befristetes Recht gibt.
const AGENT_GRANT: &str = "agent.grant";

/// Name des Werkzeugs, das es zurücknimmt.
const AGENT_REVOKE_GRANT: &str = "agent.revoke_grant";

/// Antwort ohne Spawner.
const UNAVAILABLE: &str = "temporary rights are not available in this session";

/// Liefert den Spawner je Aufruf; `None`, wenn er schon abgebaut ist.
type SpawnerSource = Arc<dyn Fn() -> Option<Arc<ManagedAgentSpawner>> + Send + Sync>;

/// Bietet genau die Werkzeuge aus
/// [`harw_registry_defaults::profile::AGENT_GRANT_TOOLS`] an.
pub struct AgentGrantToolProvider {
    spawner: SpawnerSource,
}

/// Baut den [`AgentGrantToolProvider`].
///
/// # Argumente
/// - `spawner` (`Fn() -> Option<Arc<ManagedAgentSpawner>>`): liefert den
///   Spawner je Aufruf; bei `None` scheitern beide Werkzeuge mit einem klaren
///   Fehler.
///
/// # Rückgabe
/// Den Provider für die Wurzel-Registry.
#[must_use]
pub fn agent_grant_provider<S>(spawner: S) -> AgentGrantToolProvider
where
    S: Fn() -> Option<Arc<ManagedAgentSpawner>> + Send + Sync + 'static,
{
    AgentGrantToolProvider {
        spawner: Arc::new(spawner),
    }
}

impl ToolProvider for AgentGrantToolProvider {
    fn tools(&self) -> Vec<ToolSpec> {
        vec![grant_spec(), revoke_spec()]
    }

    fn executor(&self, name: &ToolName) -> Option<Arc<dyn ToolExecutor>> {
        let spawner = Arc::clone(&self.spawner);
        match name.as_str() {
            AGENT_GRANT => Some(Arc::new(GrantExecutor { spawner })),
            AGENT_REVOKE_GRANT => Some(Arc::new(RevokeExecutor { spawner })),
            _ => None,
        }
    }
}

/// Eine Liste von Namen.
fn names_property(description: &str) -> JsonSchema {
    JsonSchema {
        items: Some(Box::new(JsonSchema {
            schema_type: Some(JsonSchemaType::String),
            ..JsonSchema::default()
        })),
        ..property(JsonSchemaType::Array, description)
    }
}

/// Das Schema von `agent.grant`. Die Feldnamen sind die des Parsers in
/// `harw_core::delegation_grants`, der unbekannte Felder ablehnt.
///
/// Bewusst nicht `strict`: dort würden weggelassene Listen zu `null`, und das
/// lehnt der Parser ab.
fn grant_spec() -> ToolSpec {
    let props = BTreeMap::from([
        (
            "distribution".to_owned(),
            string_property("Only worker_execution. Grants cannot appoint supervisors or grant the right to issue grants."),
        ),
        (
            "request_id".to_owned(),
            string_property(
                "Id of an open request for a missing right. Give either this or run, never both.",
            ),
        ),
        (
            "run".to_owned(),
            string_property(
                "Session id of the running orchestrator. Only without request_id; then name at \
                 least one tool, target or host.",
            ),
        ),
        (
            "tools".to_owned(),
            names_property("Exact names of the tools it may pass on."),
        ),
        (
            "targets".to_owned(),
            names_property("Workers it may start only because of this right."),
        ),
        (
            "workers".to_owned(),
            names_property(
                "Workers the right counts for. Without them it counts for the targets, or for \
                 the exact eligible workers shown at review. Later additions receive nothing.",
            ),
        ),
        (
            "hosts".to_owned(),
            names_property(
                "Additional network hosts for the worker: exact host names, no wildcard, port or \
                 URL.",
            ),
        ),
        (
            "uses".to_owned(),
            property(
                JsonSchemaType::Integer,
                "Number of worker starts, 1 to 32. Default 1.",
            ),
        ),
        (
            "minutes".to_owned(),
            property(
                JsonSchemaType::Integer,
                "Time limit in minutes, 1 to 1440. Default 15.",
            ),
        ),
        (
            "until_run_ends".to_owned(),
            property(
                JsonSchemaType::Boolean,
                "Drop the defaults: without uses or minutes the right then lasts until the run \
                 of the orchestrator ends.",
            ),
        ),
        (
            "reason".to_owned(),
            string_property("Why it is needed, in one sentence. The user sees it as your words."),
        ),
    ]);
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(AGENT_GRANT),
        description: "Give a running orchestrator below you a temporary right it may pass on to a \
                      worker but never use itself. Give exactly one of request_id and run. With \
                      request_id the rights come from the recorded request, and the lists may \
                      only narrow it. The default is one worker start within 15 minutes. The \
                      user decides about every right; never claim that it was approved. It never \
                      outlives the run of the orchestrator."
            .to_owned(),
        parameters: object_schema(props, &["reason"]),
        strict: false,
    })
}

fn revoke_spec() -> ToolSpec {
    let props = BTreeMap::from([
        (
            "id".to_owned(),
            string_property(
                "Id of a temporary right, or of an open request, which is refused then.",
            ),
        ),
        (
            "explanation".to_owned(),
            string_property("One sentence for the orchestrator."),
        ),
    ]);
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(AGENT_REVOKE_GRANT),
        description: "Take a temporary right back or refuse an open request for one. New starts \
                      stop at once, and the workers started with the right are cancelled; the \
                      orchestrator and its other workers continue."
            .to_owned(),
        parameters: object_schema(props, &["id"]),
        strict: false,
    })
}

struct GrantExecutor {
    spawner: SpawnerSource,
}

impl ToolExecutor for GrantExecutor {
    fn execute<'a>(
        &'a self,
        context: &'a ToolExecutionContext,
        call: &'a ToolCall,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            let Some(spawner) = (self.spawner)() else {
                return Ok(ToolOutput::error(format!("{AGENT_GRANT}: {UNAVAILABLE}")));
            };
            // Allein Sitzung und Aufruf: alles andere steht in der geprüften
            // Bitte.
            Ok(
                match spawner.activate_grant(context.session_id(), &call.id) {
                    Ok(summary) => ToolOutput::json(granted(&summary)),
                    Err(error) => {
                        ToolOutput::error(format!("{AGENT_GRANT}: {}", error.message))
                    }
                },
            )
        })
    }
}

struct RevokeExecutor {
    spawner: SpawnerSource,
}

/// Die Argumente von `agent.revoke_grant`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeArgs {
    id: String,
    #[serde(default)]
    explanation: Option<String>,
}

impl ToolExecutor for RevokeExecutor {
    fn execute<'a>(
        &'a self,
        context: &'a ToolExecutionContext,
        call: &'a ToolCall,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            let args: RevokeArgs = match parse_args(AGENT_REVOKE_GRANT, &call.arguments) {
                Ok(args) => args,
                Err(output) => return Ok(output),
            };
            let Some(spawner) = (self.spawner)() else {
                return Ok(ToolOutput::error(format!(
                    "{AGENT_REVOKE_GRANT}: {UNAVAILABLE}"
                )));
            };
            let explanation = args
                .explanation
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty());
            Ok(
                match spawner.revoke_grant(context.session_id(), args.id.trim(), explanation) {
                    Ok(ended) => ToolOutput::json(revoked(&ended)),
                    // Unverändert: für fremde, beendete und unbekannte
                    // Kennungen dieselbe Meldung.
                    Err(error) => ToolOutput::error(error.message),
                },
            )
        })
    }
}

/// Was jetzt gilt, für wen und bis wann. `null` in `starts_left` und
/// `seconds_left` heißt „ohne eigene Grenze“, nie 0.
fn granted(summary: &GrantSummary) -> serde_json::Value {
    let ends = if summary.uses_left.is_none() && summary.seconds_left.is_none() {
        "when the run of this orchestrator ends"
    } else {
        "at the first limit reached, at the latest when the run of this orchestrator ends"
    };
    serde_json::json!({
        "status": "active",
        "id": summary.id,
        "receiver": summary.receiver.as_str(),
        "receiver_role": summary.receiver_role,
        "workers": summary.workers,
        "tools": summary.tools,
        "permissions": summary.permissions,
        "hosts": summary.hosts,
        "newly_allowed_workers": summary.targets,
        "starts_left": summary.uses_left,
        "seconds_left": summary.seconds_left,
        "ends": ends,
    })
}

fn revoked(ended: &GrantRevocation) -> serde_json::Value {
    serde_json::json!({
        "id": ended.id,
        "status": "ended",
        "cancelled_workers": ended.cancelled.len(),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use harw_authority::{
        Permission, PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry,
    };
    use harw_core::{ChildLimits, SessionManager};
    use harw_registry_defaults::profile::AGENT_GRANT_TOOLS;
    use harw_types::{SessionId, TenantId, ToolCallId, TurnId, WorkspaceId};

    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    fn function(spec: &ToolSpec) -> &FunctionToolSpec {
        let ToolSpec::Function(function) = spec;
        function
    }

    fn context(dir: &tempfile::TempDir) -> TestResult<ToolExecutionContext> {
        let root = dir.path().join("project");
        std::fs::create_dir_all(&root).map_err(ctx("project dir"))?;
        let tenant = TenantId::from_str("t");
        let workspace = WorkspaceId::from_str("project");
        let binding = WorkspaceRegistry::build(
            dir.path(),
            [WorkspaceRegistration {
                tenant: tenant.clone(),
                workspace: workspace.clone(),
                root,
            }],
        )
        .map_err(ctx("workspace registry"))?
        .resolve(&tenant, &workspace)
        .map_err(ctx("workspace binding"))?;
        Ok(ToolExecutionContext::new(
            SessionId::new(),
            TurnId::new(),
            SandboxSpec::from_resolved(
                binding,
                PermissionSet::from_policy([Permission::ReadWorkspace]),
            ),
        ))
    }

    fn spawner() -> Arc<ManagedAgentSpawner> {
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        Arc::new(
            ManagedAgentSpawner::new(
                Arc::new(std::sync::Mutex::new(SessionManager::new(events))),
                ChildLimits::conservative(),
            )
            .with_grant_policy(harw_registry_defaults::tool_permission, Vec::new()),
        )
    }

    /// Die Fehlermeldung eines Aufrufs, der scheitern muss.
    async fn refusal(
        provider: &AgentGrantToolProvider,
        tool: &str,
        arguments: serde_json::Value,
    ) -> TestResult<String> {
        let dir = tempfile::tempdir()?;
        let context = context(&dir)?;
        let call = ToolCall {
            id: ToolCallId::new(),
            name: ToolName::new(tool),
            arguments,
        };
        let executor = provider
            .executor(&call.name)
            .ok_or(TestError::Missing("executor"))?;
        match executor
            .execute(&context, &call)
            .await
            .map_err(ctx("tool call"))?
        {
            ToolOutput::Error { message } => Ok(message),
            other => Err(TestError::Unexpected(format!("{tool}: {other:?}"))),
        }
    }

    #[test]
    fn provider_offers_exactly_the_grant_tools_and_none_in_parallel() {
        let provider = agent_grant_provider(|| None);
        let specs = provider.tools();
        let names: Vec<&str> = specs
            .iter()
            .map(|spec| function(spec).name.as_str())
            .collect();
        assert_eq!(names, AGENT_GRANT_TOOLS);
        for name in AGENT_GRANT_TOOLS {
            let name = ToolName::new(*name);
            assert!(provider.executor(&name).is_some(), "{name:?}");
            assert!(!provider.parallel_safe(&name), "{name:?}");
        }
        assert!(provider.executor(&ToolName::new("agent.cancel")).is_none());
    }

    /// Ein `strict`-Schema würde weggelassene Listen zu `null` machen, und das
    /// lehnt der Parser des Kerns ab; ebenso jedes Feld, das er nicht kennt.
    #[test]
    fn the_schemas_name_exactly_the_fields_of_the_parsers() -> TestResult {
        for (spec, fields, required) in [
            (
                grant_spec(),
                vec![
                    "distribution",
                    "hosts",
                    "minutes",
                    "reason",
                    "request_id",
                    "run",
                    "targets",
                    "tools",
                    "until_run_ends",
                    "uses",
                    "workers",
                ],
                "reason",
            ),
            (revoke_spec(), vec!["explanation", "id"], "id"),
        ] {
            let function = function(&spec);
            assert!(!function.strict);
            let properties = function
                .parameters
                .properties
                .as_ref()
                .ok_or(TestError::Missing("properties"))?;
            let names: Vec<&str> = properties.keys().map(String::as_str).collect();
            assert_eq!(names, fields);
            assert_eq!(
                function.parameters.required.as_deref(),
                Some([required.to_owned()].as_slice())
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn without_a_spawner_both_tools_say_so() -> TestResult {
        let provider = agent_grant_provider(|| None);
        for (tool, arguments) in [
            (AGENT_GRANT, serde_json::json!({"reason": "r"})),
            (AGENT_REVOKE_GRANT, serde_json::json!({"id": "g"})),
        ] {
            assert_eq!(
                refusal(&provider, tool, arguments).await?,
                format!("{tool}: {UNAVAILABLE}")
            );
        }
        Ok(())
    }

    /// Ein Aufruf, den niemand geprüft hat, aktiviert nichts.
    #[tokio::test]
    async fn an_unreviewed_grant_is_refused() -> TestResult {
        let spawner = spawner();
        let provider = agent_grant_provider(move || Some(Arc::clone(&spawner)));
        let message = refusal(
            &provider,
            AGENT_GRANT,
            serde_json::json!({"run": "someone", "tools": ["shell.exec"], "reason": "r"}),
        )
        .await?;
        assert_eq!(
            message,
            "agent.grant: no reviewed temporary right waits for this call"
        );
        Ok(())
    }

    #[tokio::test]
    async fn revoking_needs_an_id_and_no_other_fields() -> TestResult {
        let spawner = spawner();
        let provider = agent_grant_provider(move || Some(Arc::clone(&spawner)));
        for arguments in [
            serde_json::json!({}),
            serde_json::json!({"explanation": "not needed"}),
            serde_json::json!({"id": "g", "run": "someone"}),
        ] {
            let message = refusal(&provider, AGENT_REVOKE_GRANT, arguments).await?;
            assert!(
                message.starts_with("agent.revoke_grant: ungültige Argumente"),
                "{message}"
            );
        }
        // Eine unbekannte Kennung steht nicht in der Antwort.
        let message = refusal(
            &provider,
            AGENT_REVOKE_GRANT,
            serde_json::json!({"id": "unknown-right", "explanation": " "}),
        )
        .await?;
        assert!(!message.contains("unknown-right"), "{message}");
        Ok(())
    }

    #[test]
    fn an_unlimited_right_reports_null_and_never_zero() {
        let mut summary = GrantSummary {
            id: "g".to_owned(),
            receiver: SessionId::new(),
            receiver_role: "research-orchestrator".to_owned(),
            tools: BTreeSet::from(["shell.exec".to_owned()]),
            permissions: BTreeSet::from([Permission::ExecuteProcess]),
            hosts: BTreeSet::new(),
            targets: BTreeSet::from(["executor".to_owned()]),
            workers: BTreeSet::from(["executor".to_owned()]),
            uses_left: None,
            seconds_left: None,
            in_transit: false,
        };
        let unlimited = granted(&summary);
        assert_eq!(unlimited["status"], "active");
        assert!(unlimited["starts_left"].is_null());
        assert!(unlimited["seconds_left"].is_null());
        assert_eq!(unlimited["ends"], "when the run of this orchestrator ends");
        assert_eq!(
            unlimited["newly_allowed_workers"],
            serde_json::json!(["executor"])
        );

        summary.uses_left = Some(1);
        summary.seconds_left = Some(900);
        let limited = granted(&summary);
        assert_eq!(limited["starts_left"], 1);
        assert_eq!(limited["seconds_left"], 900);
        assert_ne!(limited["ends"], unlimited["ends"]);
    }
}
