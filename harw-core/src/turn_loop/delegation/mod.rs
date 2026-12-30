//! Generated delegation tools and background handoff.

use super::*;
use harw_extension_api::{
    MIXED_TASK_KIND, MissingRights, RightRequestState, SelectionRecord, SelectionRefusal,
    SelectionRequest, TargetGroup, select_target,
};

/// Liest den angezeigten Auftrag eines Handoff-Calls aus dessen Argumenten.
///
/// # Beschreibung
/// Zuerst zählt ein nicht leerer JSON-String unter `"task"` (die heutige
/// Schreibweise der Handoff-Werkzeuge), danach einer unter `"question"` (die
/// ältere). Jede andere Form (Objekt, Zahl, fehlender Schlüssel, leerer
/// Text) ergibt `None`: die Argumente stammen vom Modell, und ein
/// Ereignisfeld darf keinen Wert behaupten, den das Modell so nicht geliefert
/// hat. Ohne diese Reihenfolge zeigte die Oberfläche für jeden Handoff mit
/// `task` „(kein Auftrag angegeben)".
///
/// # Arguments
/// - `arguments` (`&serde_json::Value`): die Argumente des Handoff-Calls.
///
/// # Returns
/// `Some(auftrag)` als eigener `String`, sonst `None`.
pub(super) fn child_question(arguments: &serde_json::Value) -> Option<String> {
    ["task", "question"].iter().find_map(|field| {
        arguments
            .get(*field)
            .and_then(serde_json::Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(ToOwned::to_owned)
    })
}

/// Error text for the retired `background:false` / `wait:true` delegation
/// parameters. Old transcripts and models may still send them; they are
/// refused with an explanation instead of being silently reinterpreted.
pub(super) const LEGACY_INLINE_DELEGATION_ERROR: &str = "Delegation is background-only: the parameters \
`background:false` and `wait:true` no longer exist. Starting an agent returns immediately with \
its ids; the result and intermediate states are delivered to you automatically (notifications / \
auto-turn). Do not wait or poll. Repeat the call without these parameters and continue with \
other work.";

/// Error text when the session has no background executor for delegation.
pub(super) const NO_BACKGROUND_EXECUTOR_ERROR: &str = "Delegation is background-only and no background \
executor is configured in this session (no agent job submitter is registered and the host \
declared no in-process background launcher), so the agent was not started. There is no \
foreground fallback; delegation is unavailable here. Continue without delegating.";

/// Delegation is always background. Returns the tool error for a start that is
/// not admissible: a legacy inline request (`background:false` / `wait:true`)
/// or a session without an agent job submitter. Checked before the child is
/// spawned so a refused start never leaks a child session.
pub(super) fn background_only_refusal(
    session: &AgentSession,
    arguments: &serde_json::Value,
) -> Option<ToolCallResult> {
    let flag = |field: &str| arguments.get(field).and_then(serde_json::Value::as_bool);
    if flag("background") == Some(false) || flag("wait") == Some(true) {
        return Some(ToolCallResult::error(LEGACY_INLINE_DELEGATION_ERROR));
    }
    if session.registry().agent_job_submitter().is_none() && !session.host_background_launcher() {
        return Some(ToolCallResult::error(NO_BACKGROUND_EXECUTOR_ERROR));
    }
    None
}

/// Hands a freshly admitted child to the background executor.
///
/// # Returns
/// `Some(result)`: the tool result to record (the one-time start confirmation,
/// or a detailed error after the child was released because the submit
/// failed; never an `Err` that would abort the turn and leak the child).
/// `None`: no durable submitter, but the host declared an in-process launcher;
/// the caller yields `AwaitingChild` for the host to detach (never inline).
pub(super) async fn detach_admitted_child(
    session: &AgentSession,
    spawner: &Arc<dyn harw_extension_api::AgentSpawner>,
    child: &SessionId,
    role: &str,
    question: Option<&str>,
) -> Option<ToolCallResult> {
    let Some(submitter) = session.registry().agent_job_submitter().cloned() else {
        if session.host_background_launcher() {
            return None;
        }
        spawner.child_finished(child);
        return Some(ToolCallResult::error(NO_BACKGROUND_EXECUTOR_ERROR));
    };
    match submitter.submit_child(child, question).await {
        Ok(job) => Some(agent_job_started_result(&job, role)),
        Err(error) => {
            tracing::warn!(child = %child, role, error = %error, "turn.delegation.submit_failed");
            spawner.child_finished(child);
            Some(ToolCallResult::error(format!(
                "The '{role}' agent was admitted but could not be started in the background: \
                 {error}. The child was released and nothing is running for it. Retry the \
                 delegation, or continue without it."
            )))
        }
    }
}

/// One-time confirmation returned to the model when a background agent started.
pub(super) fn agent_job_started_result(
    handle: &harw_extension_api::AgentJobHandle,
    role: &str,
) -> ToolCallResult {
    ToolCallResult::success(serde_json::json!({
        "work_id": handle.work_id.as_str(),
        "child_id": handle.child.as_str(),
        "role": role,
        "status": "started",
        "async": true,
        "hint": "Started in the background. The result and intermediate states are delivered to you automatically; do not wait or poll. Continue with other work."
    }))
}

/// Argument name of the selection record in the spawn context and in the start
/// result. Only the runtime writes it; the same field from a model is dropped.
const SELECTION_FIELD: &str = "selection";

/// Arguments that steer the selection of the target. They never reach the
/// child: not its task, not its spawn context.
const SELECTION_ARGUMENTS: [&str; 5] =
    ["agent", "role", "task_kind", "user_named", SELECTION_FIELD];

/// The spawn context of a delegation: its arguments plus the selection record.
///
/// Without `instructions` the child controller reads the context itself as the
/// task of the child, so the record is left out then.
pub(super) fn selection_context(
    mut arguments: serde_json::Value,
    instructions: Option<&str>,
    selection: Option<&SelectionRecord>,
) -> serde_json::Value {
    if instructions.is_some()
        && let Some(selection) = selection
        && let Some(object) = arguments.as_object_mut()
        && let Ok(record) = serde_json::to_value(selection)
    {
        object.insert(SELECTION_FIELD.to_owned(), record);
    }
    arguments
}

/// Adds the selection record to a successful start result. Errors and results
/// that are no object stay unchanged.
pub(super) fn with_selection(
    result: ToolCallResult,
    selection: Option<&SelectionRecord>,
) -> ToolCallResult {
    let Some(selection) = selection else {
        return result;
    };
    match result {
        ToolCallResult::Success { mut value } => {
            if let Some(object) = value.as_object_mut()
                && let Ok(record) = serde_json::to_value(selection)
            {
                object.insert(SELECTION_FIELD.to_owned(), record);
            }
            ToolCallResult::Success { value }
        }
        error @ ToolCallResult::Error { .. } => error,
    }
}

/// Name of the field, and of the last line of an error, that names a recorded
/// missing right.
const MISSING_RIGHTS_FIELD: &str = "missing_rights";

/// Adds the open request the runtime recorded for `call_id` to the answer, so
/// that the model can ask for exactly this right.
///
/// A success object gets a field, an error a last line: its start may be a
/// marker other code looks for. Without a record the answer stays as it is.
pub(super) fn with_missing_rights(
    result: ToolCallResult,
    session: &AgentSession,
    call_id: &ToolCallId,
) -> ToolCallResult {
    let Some(request) = session.registry().spawner().and_then(|spawner| {
        spawner
            .grant_view(session.id())
            .requests
            .into_iter()
            .rfind(|request| {
                &request.session == session.id()
                    && request.state == RightRequestState::Open
                    && request.call_id.as_ref() == Some(call_id)
            })
    }) else {
        return result;
    };
    let missing = serde_json::json!({
        "request_id": request.id,
        "target": request.missing.target,
        "target_not_granted": request.missing.target_not_granted,
        "tools": request.missing.tools,
        "permissions": request.missing.permissions,
    });
    match result {
        ToolCallResult::Success { mut value } => {
            if let Some(object) = value.as_object_mut() {
                object.insert(MISSING_RIGHTS_FIELD.to_owned(), missing);
            }
            ToolCallResult::Success { value }
        }
        ToolCallResult::Error { message } => ToolCallResult::Error {
            message: format!("{message}\n{MISSING_RIGHTS_FIELD}: {missing}"),
        },
    }
}

/// Argumentfelder eines Handoff-Calls, die — in dieser Reihenfolge — als
/// Arbeitsauftrag des Kindes gelesen werden. `"question"` ist die ältere
/// Schreibweise (siehe [`child_question`]).
pub(super) const HANDOFF_TASK_FIELDS: [&str; 4] = ["task", "instructions", "objective", "question"];

/// Leitet den Arbeitsauftrag (`SpawnInput::instructions`) eines Handoff-Calls
/// aus dessen Argumenten ab.
///
/// # Beschreibung
/// Das erste nicht-leere String-Feld aus [`HANDOFF_TASK_FIELDS`] ist der
/// Auftrag; ein zusätzliches nicht-leeres String-Feld `"context"` wird als
/// eigener Absatz angehängt, damit das Kind den Kontext in seinem ersten
/// Nutzer-Turn tatsächlich sieht. Fehlt ein solches Feld, wird das gesamte
/// Argument-JSON als Text übergeben (ein nackter JSON-String als sein Inhalt).
/// `null`, ein leeres Objekt und ein leerer String tragen keinen Auftrag und
/// ergeben `None` — der Spawner fällt dann auf `SpawnInput::context` zurück.
///
/// # Arguments
/// - `arguments` (`&serde_json::Value`): die vom Modell gelieferten Argumente.
///
/// # Returns
/// `Some(auftrag)` oder `None`, wenn die Argumente nichts Verwertbares tragen.
pub(super) fn handoff_instructions(arguments: &serde_json::Value) -> Option<String> {
    // Runde 9, E4: vorab erteilte Freigaben der Nutzerin führen den Auftrag an.
    crate::user_approval::with_user_approval(handoff_task_text(arguments), arguments)
}

/// Der Auftragstext eines Handoff-Calls ohne Freigabe-Zeile (siehe
/// [`handoff_instructions`]).
pub(super) fn handoff_task_text(arguments: &serde_json::Value) -> Option<String> {
    let non_empty_field = |field: &str| {
        arguments
            .get(field)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    if let Some(task) = HANDOFF_TASK_FIELDS
        .iter()
        .find_map(|field| non_empty_field(field))
    {
        return Some(match non_empty_field("context") {
            Some(context) => format!("{task}\n\nKontext:\n{context}"),
            None => task.to_owned(),
        });
    }
    match arguments {
        serde_json::Value::Null => None,
        serde_json::Value::Object(map) if map.is_empty() => None,
        serde_json::Value::String(text) => {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_owned())
        }
        other => Some(other.to_string()),
    }
}

/// Prüft, ob ein Rollenname als Suffix eines Handoff-Werkzeugnamens taugt.
///
/// Provider verlangen Werkzeugnamen aus `[A-Za-z0-9_-]` mit höchstens 64
/// Zeichen; ein Name außerhalb davon würde den ganzen Request ungültig
/// machen und wird deshalb nicht als Werkzeug angeboten (der textuelle
/// Delegationsblock nennt ihn weiterhin).
pub(super) fn is_valid_handoff_role(role: &str) -> bool {
    !role.is_empty()
        && HANDOFF_PREFIX.len() + role.len() <= 64
        && role
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Rollenname des Host-Shell-Arms der UIA, der Root-Befehle über
/// `host.sudo_exec` anfragen darf (`harw_registry_defaults::profile::
/// role_names::UIA_SHELL_WORKER`; `harw-core` hängt nicht von
/// `harw-registry-defaults` ab, deshalb als Literal).
pub(super) const SUDO_HANDOFF_ROLE: &str = "uia-shell-worker";

/// Zusatz zur Beschreibung von `transfer_to_<role>` für Rollen, deren Zweck
/// das Modell sonst nicht aus dem Namen errät.
///
/// # Beschreibung
/// Heute nur `uia-shell-worker`: ohne diesen Satz sagte die UIA „sudo geht
/// nicht“, statt Root-Befehle dorthin zu delegieren. Jede andere Rolle
/// bekommt einen leeren Zusatz (Beschreibung unverändert).
pub(super) fn handoff_role_hint(role: &str) -> &'static str {
    if role == SUDO_HANDOFF_ROLE {
        " Host- und Root-Befehle (sudo): sudo funktioniert über diesen Agenten — er fragt \
         `host.sudo_exec` an, der Nutzer bestätigt den exakten Befehl im Freigabefenster der \
         TUI und gibt dort sein Passwort ein, falls sudo eines verlangt. Im Auftrag exakten \
         Befehl und Grund nennen, nie ein Passwort."
    } else {
        ""
    }
}

/// Plan R9, Teil C: das eine Delegationswerkzeug für große Ziellisten
/// (mehr als [`crate::delegation_visibility::DELEGATE_TOOL_THRESHOLD`]
/// sichtbare Ziele). Es läuft durch dieselbe Handoff-Erkennung wie
/// `transfer_to_<name>` ([`delegation_step`]).
pub const AGENTS_DELEGATE_TOOL: &str = "agents.delegate";

/// Plan R9, Teil C: der Katalog der sichtbaren Delegationsziele
/// ([`agents_catalog_result`]); nur angeboten, wenn der Aufrufer Ziele sieht.
pub const AGENTS_CATALOG_TOOL: &str = "agents.catalog";

/// Values of the `role` argument of `agents.delegate`.
const ROLE_ORCHESTRATOR: &str = "orchestrator";
const ROLE_WORKER: &str = "worker";

/// Höchstlänge (Zeichen) der Einzeilen-Beschreibung eines Ziels in der
/// Beschreibung von `transfer_to_<name>`.
pub const HANDOFF_DESCRIPTION_CHARS: usize = 90;

/// Die erste Zeile bzw. der erste Satz von `text`, auf `max` Zeichen gekappt
/// (mit `…`). Leer bleibt leer.
pub(super) fn one_line(text: &str, max: usize) -> String {
    let line = text.trim().lines().next().unwrap_or_default().trim();
    let sentence = match line.find(". ") {
        Some(index) => &line[..=index],
        None => line,
    };
    if sentence.chars().count() <= max {
        return sentence.to_owned();
    }
    let mut capped: String = sentence.chars().take(max.saturating_sub(1)).collect();
    capped.push('…');
    capped
}

/// Die gemeinsamen Felder von `transfer_to_<name>` und `agents.delegate`
/// (`task`, `context`, `continue_from`, `user_approved`).
///
/// # Beschreibung
/// Plan R9, Teil C: die Beschreibungen sind bewusst knapp — sie stehen in
/// jeder Delegationsdefinition und damit in jedem Prompt.
pub(super) fn handoff_properties() -> BTreeMap<String, JsonSchema> {
    let string_property = |description: &str| JsonSchema {
        schema_type: Some(JsonSchemaType::String),
        description: Some(description.to_owned()),
        ..JsonSchema::default()
    };
    let mut properties = BTreeMap::new();
    properties.insert(
        "task".to_owned(),
        string_property("Konkreter, eigenständig verständlicher Arbeitsauftrag."),
    );
    properties.insert(
        "context".to_owned(),
        string_property("Optional: Fakten, Pfade, Randbedingungen."),
    );
    // Runde 5, Teil J: Fortsetzung eines beendeten eigenen Kindes derselben
    // Rolle; geprüft von `ManagedAgentSpawner::admit`.
    properties.insert(
        "continue_from".to_owned(),
        string_property(
            "Optional: ID eines eigenen beendeten Kindes dieser Rolle; setzt mit dessen \
             Übergabe fort (max. 3×).",
        ),
    );
    // Runde 9, Teil E4: vorab erteilte Freigaben der Nutzerin.
    properties.insert(
        crate::user_approval::USER_APPROVED_FIELD.to_owned(),
        crate::user_approval::user_approved_schema(),
    );
    properties
}

/// Ein geschlossenes Objekt-Schema mit Pflichtfeldern.
pub(super) fn closed_object(
    properties: BTreeMap<String, JsonSchema>,
    required: &[&str],
) -> JsonSchema {
    JsonSchema {
        schema_type: Some(JsonSchemaType::Object),
        properties: Some(properties),
        required: Some(required.iter().map(|field| (*field).to_owned()).collect()),
        additional_properties: Some(Box::new(AdditionalProperties::Bool(false))),
        ..JsonSchema::default()
    }
}

/// Baut die Werkzeugdefinition `transfer_to_<role>` für ein Delegationsziel.
///
/// # Beschreibung
/// Schema: [`handoff_properties`] (`task` Pflicht), keine weiteren Felder.
/// Die Ausführung übernimmt die Handoff-Erkennung in `drive_turn`
/// ([`handoff_role`]), nicht ein `ToolExecutor`. Plan R9, Teil C: die
/// Beschreibung trägt die Einzeilen-Beschreibung des Ziels (höchstens
/// [`HANDOFF_DESCRIPTION_CHARS`] Zeichen), damit das Modell ohne Katalog
/// weiß, wofür der Agent da ist.
///
/// # Arguments
/// - `role` (`&str`): exakter Rollenname des Delegationsziels.
/// - `description` (`Option<&str>`): Beschreibung des Ziels, falls bekannt.
///
/// # Returns
/// Die Function-Tool-Spezifikation.
pub(super) fn handoff_tool_spec(role: &str, description: Option<&str>) -> ToolSpec {
    let summary = description
        .map(|text| one_line(text, HANDOFF_DESCRIPTION_CHARS))
        .filter(|text| !text.is_empty())
        .map(|text| format!(" {text}"))
        .unwrap_or_default();
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(format!("{HANDOFF_PREFIX}{role}")),
        description: format!(
            "Delegates to '{role}'. Always runs in the background: returns immediately with ids; the result and progress arrive automatically (no waiting or polling).{summary}{}",
            handoff_role_hint(role)
        ),
        parameters: closed_object(handoff_properties(), &["task"]),
        strict: false,
    })
}

/// The task kinds a caller may state for `targets`: every declared kind,
/// trimmed and in lower case, plus [`MIXED_TASK_KIND`]; sorted, no duplicates.
fn selection_task_kinds(targets: &[&DelegationTargetInfo]) -> Vec<serde_json::Value> {
    targets
        .iter()
        .flat_map(|target| &target.task_kinds)
        .map(|kind| kind.trim().to_lowercase())
        .filter(|kind| !kind.is_empty())
        .chain(std::iter::once(MIXED_TASK_KIND.to_owned()))
        .collect::<BTreeSet<String>>()
        .into_iter()
        .map(serde_json::Value::String)
        .collect()
}

/// Adds the optional fields `task_kind` and `user_named`, shared by
/// `agents.delegate` and the `transfer_to_*` of a generic orchestrator.
fn insert_selection_properties(
    properties: &mut BTreeMap<String, JsonSchema>,
    task_kinds: Vec<serde_json::Value>,
) {
    properties.insert(
        "task_kind".to_owned(),
        JsonSchema {
            schema_type: Some(JsonSchemaType::String),
            description: Some(format!(
                "Optional: Art der Aufgabe; `{MIXED_TASK_KIND}`, wenn sie mehrere Bereiche \
                 umfasst."
            )),
            enum_values: Some(task_kinds),
            ..JsonSchema::default()
        },
    );
    properties.insert(
        "user_named".to_owned(),
        JsonSchema {
            schema_type: Some(JsonSchemaType::Boolean),
            description: Some(
                "Optional: true nur, wenn die Nutzerin genau diesen Agenten genannt hat."
                    .to_owned(),
            ),
            ..JsonSchema::default()
        },
    );
}

/// Plan R9, Teil C: die Werkzeugdefinition `agents.delegate` —
/// `{task, agent?, role?, task_kind?, user_named?, context?, continue_from?,
/// user_approved?}`, `agent` als Enum der sichtbaren Ziele.
///
/// # Beschreibung
/// `agent` darf fehlen, wenn `role` gesetzt ist; dann wählt
/// [`harw_extension_api::select_target`] das beste Ziel. Die Beschreibung
/// nennt je Ziel den Zweck in einer Zeile (höchstens
/// [`HANDOFF_DESCRIPTION_CHARS`] Zeichen). Alles ist sortiert, damit das
/// Schema unabhängig von der Reihenfolge der Ziele Cache-stabil bleibt.
pub(super) fn agents_delegate_tool_spec(targets: &[&DelegationTargetInfo]) -> ToolSpec {
    let mut targets = targets.to_vec();
    targets.sort_by(|a, b| a.name.cmp(&b.name));
    let mut properties = handoff_properties();
    properties.insert(
        "agent".to_owned(),
        JsonSchema {
            schema_type: Some(JsonSchemaType::String),
            description: Some(
                "Optional: Ziel-Agent; ohne ihn wird nach `role` und Auftrag gewählt. \
                 Details: `agents.catalog`."
                    .to_owned(),
            ),
            enum_values: Some(
                targets
                    .iter()
                    .map(|target| serde_json::Value::String(target.name.clone()))
                    .collect(),
            ),
            ..JsonSchema::default()
        },
    );
    properties.insert(
        "role".to_owned(),
        JsonSchema {
            schema_type: Some(JsonSchemaType::String),
            description: Some("Rolle des Ziels; nötig, wenn `agent` fehlt.".to_owned()),
            enum_values: Some(vec![
                serde_json::Value::String(ROLE_ORCHESTRATOR.to_owned()),
                serde_json::Value::String(ROLE_WORKER.to_owned()),
            ]),
            ..JsonSchema::default()
        },
    );
    insert_selection_properties(&mut properties, selection_task_kinds(&targets));
    let mut description = "Delegates to a visible agent. Always runs in the background: returns immediately with ids; the result and progress arrive automatically (no waiting or polling). `agent` may be omitted if `role` is given: the best suitable agent is chosen then. Agents:"
        .to_owned();
    for target in &targets {
        description.push_str("\n- ");
        description.push_str(&target.name);
        let purpose = one_line(
            target.description.as_deref().unwrap_or_default(),
            HANDOFF_DESCRIPTION_CHARS,
        );
        if !purpose.is_empty() {
            description.push_str(": ");
            description.push_str(&purpose);
        }
        description.push_str(handoff_role_hint(&target.name));
    }
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(AGENTS_DELEGATE_TOOL),
        description,
        parameters: closed_object(properties, &["task"]),
        strict: false,
    })
}

/// Plan R9, Teil C: die Werkzeugdefinition `agents.catalog {query?, role?}`.
pub(super) fn agents_catalog_tool_spec() -> ToolSpec {
    let mut properties = BTreeMap::new();
    properties.insert(
        "query".to_owned(),
        JsonSchema {
            schema_type: Some(JsonSchemaType::String),
            description: Some("Optional: Suchbegriffe (Name, Beschreibung, Skills).".to_owned()),
            ..JsonSchema::default()
        },
    );
    properties.insert(
        "role".to_owned(),
        JsonSchema {
            schema_type: Some(JsonSchemaType::String),
            description: Some(
                "Optional: nur diese Organisationsrolle (worker, child-orchestrator, …)."
                    .to_owned(),
            ),
            ..JsonSchema::default()
        },
    );
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(AGENTS_CATALOG_TOOL),
        description: "Listet die Agenten, an die du delegieren darfst: Rolle, Beschreibung, \
                      Skills, Rechte, Budget, eingebaut/benutzerdefiniert."
            .to_owned(),
        parameters: closed_object(properties, &[]),
        strict: false,
    })
}

/// Ob die Session ein erzeugtes Werkzeug `name` anbieten darf.
///
/// # Beschreibung
/// Wie für `transfer_to_*`: ausgelassen wird es nur, wenn ein registriertes
/// Werkzeug gleichen Namens existiert (die Registry gewinnt) oder die
/// Session-Aktivierung genau dieses Werkzeug ausdrücklich abgeschaltet hat
/// (das Profil ließe es zu, `is_tool_enabled` verneint).
pub(super) fn may_offer_generated_tool(
    session: &AgentSession,
    tools: &[ToolSpec],
    name: &ToolName,
) -> bool {
    !session.activation().explicitly_denies_tool(name)
        && !tools.iter().any(|spec| spec.name() == name.as_str())
        && !registry_owns_tool_name(session, name)
}

/// Ergänzt die Werkzeugliste einer Modellanfrage um die Delegationswerkzeuge
/// der sichtbaren Ziele.
///
/// # Beschreibung
/// Delegationsziele liefert der Spawner
/// ([`harw_extension_api::AgentSpawner::delegation_targets`]) — bereits nach
/// Sichtbarkeit **und** Plan-Modus gefiltert
/// ([`crate::delegation_visibility::delegable_in_mode`]); dessen Regeln sind
/// die Autorität, nicht das Werkzeugprofil der Session (`Minimal`/`Coding`
/// kennen keine `transfer_to_*`-Namen und würden Handoffs sonst stets
/// verbergen).
///
/// Plan R9, Teil C:
/// - höchstens [`crate::delegation_visibility::DELEGATE_TOOL_THRESHOLD`]
///   Ziele: je Ziel ein `transfer_to_<name>` mit Einzeilen-Beschreibung; das
///   des allgemeinen Orchestrators trägt zusätzlich `task_kind` und
///   `user_named`, damit eine Rückverweisung an einen Spezialisten
///   ([`delegation_step`]) beantwortet werden kann;
/// - mehr Ziele: nur `agents.delegate` mit `agent` als optionalem Enum und
///   dem Zweck jedes Ziels;
/// - in beiden Fällen `agents.catalog`.
///
/// Ein einzelnes Werkzeug entfällt, wenn ein registriertes Werkzeug gleichen
/// Namens existiert, der Name ungültig ist ([`is_valid_handoff_role`]) oder
/// die Aktivierung es ausdrücklich abschaltet ([`may_offer_generated_tool`]).
/// Danach wird wieder stabil nach Namen sortiert (Prompt-Cache, siehe
/// [`collect_tools`]).
///
/// # Arguments
/// - `session` (`&AgentSession`): liefert die Aktivierung.
/// - `tools` (`&mut Vec<ToolSpec>`): Ergebnis von [`collect_tools`].
/// - `targets` (`&[DelegationTargetInfo]`): nach Namen sortierte Ziele.
pub(super) fn append_handoff_tools(
    session: &AgentSession,
    tools: &mut Vec<ToolSpec>,
    targets: &[DelegationTargetInfo],
) {
    let valid: Vec<&DelegationTargetInfo> = targets
        .iter()
        .filter(|target| {
            let valid = is_valid_handoff_role(&target.name);
            if !valid {
                tracing::warn!(role = %target.name, "turn_loop.handoff_tool_invalid_role");
            }
            valid
        })
        .collect();
    if valid.is_empty() {
        return;
    }
    let mut added = false;
    if valid.len() > crate::delegation_visibility::DELEGATE_TOOL_THRESHOLD {
        let name = ToolName::new(AGENTS_DELEGATE_TOOL);
        if may_offer_generated_tool(session, tools, &name) {
            tools.push(agents_delegate_tool_spec(&valid));
            added = true;
        }
    } else {
        for target in &valid {
            let name = ToolName::new(format!("{HANDOFF_PREFIX}{}", target.name));
            if !may_offer_generated_tool(session, tools, &name) {
                continue;
            }
            let mut spec = handoff_tool_spec(&target.name, target.description.as_deref());
            if target.generic
                && TargetGroup::of_role_label(&target.role) == Some(TargetGroup::Orchestrator)
            {
                let ToolSpec::Function(function) = &mut spec;
                if let Some(properties) = function.parameters.properties.as_mut() {
                    insert_selection_properties(properties, selection_task_kinds(&valid));
                }
            }
            tools.push(spec);
            added = true;
        }
    }
    let catalog = ToolName::new(AGENTS_CATALOG_TOOL);
    if may_offer_generated_tool(session, tools, &catalog) {
        tools.push(agents_catalog_tool_spec());
        added = true;
    }
    if added {
        tools.sort_by(|a, b| a.name().cmp(b.name()));
    }
}

/// Ob der Turn-Loop ein erzeugtes Delegationswerkzeug (ohne
/// Registry-Ausführer) dieser Session gerade anbietet.
///
/// # Beschreibung
/// Welche Namen überhaupt erzeugte Delegationswerkzeuge sind, entscheidet
/// allein [`crate::child_approval::is_generated_delegation_tool`]; hier kommt
/// nur die Sichtbarkeit dazu — dieselben Regeln für Modus, Ziele und
/// Aktivierung wie bei der Modellanfrage ([`append_handoff_tools`]). Eine
/// Freigabe darf ein inzwischen abgeschaltetes Werkzeug nicht wieder
/// aufrufbar machen.
pub(crate) fn generated_delegation_tool_available(session: &AgentSession, name: &ToolName) -> bool {
    if !crate::child_approval::is_generated_delegation_tool(name) {
        return false;
    }
    let plan_mode = session.mode() == crate::mode::InteractionMode::Plan;
    let Some(Ok(targets)) = session_delegation_targets(session, plan_mode) else {
        return false;
    };
    let mut tools = Vec::new();
    append_handoff_tools(session, &mut tools, &targets.targets);
    tools.iter().any(|spec| spec.name() == name.as_str())
}

fn registry_owns_tool_name(session: &AgentSession, name: &ToolName) -> bool {
    session.registry().tool_providers().iter().any(|provider| {
        provider.activation_name(name).is_some()
            || provider
                .tools()
                .iter()
                .any(|spec| spec.name() == name.as_str())
    })
}

/// Plan R9, Teil C: schränkt `targets[].role` eines vorhandenen
/// `delegate_wave`-Werkzeugs auf die sichtbaren Ziele ein (Enum).
///
/// # Beschreibung
/// Das Schema von `delegate_wave` ist statisch (die Operation kennt ihren
/// Aufrufer erst beim Aufruf); die Sichtbarkeit kennt nur der Turn-Loop je
/// Anfrage. Ohne Ziele bleibt das Schema unverändert (ein leeres Enum wäre
/// ungültig) — der Aufruf scheitert dann mit einer benannten Meldung.
pub(super) fn restrict_delegate_wave_roles(tools: &mut [ToolSpec], names: &[String]) {
    if names.is_empty() {
        return;
    }
    for spec in tools.iter_mut() {
        let ToolSpec::Function(function) = spec;
        if function.name.as_str() != DELEGATE_WAVE_TOOL_NAME {
            continue;
        }
        let role = function
            .parameters
            .properties
            .as_mut()
            .and_then(|properties| properties.get_mut("targets"))
            .and_then(|targets| targets.items.as_deref_mut())
            .and_then(|item| item.properties.as_mut())
            .and_then(|properties| properties.get_mut("role"));
        if let Some(role) = role {
            role.enum_values = Some(
                names
                    .iter()
                    .map(|name| serde_json::Value::String(name.clone()))
                    .collect(),
            );
        }
    }
}

/// Name des Fan-out-Werkzeugs der Orchestratoren
/// (`harw_core_bridge::DELEGATE_WAVE_TOOL`; `harw-core` hängt nicht von der
/// Bridge ab, deshalb als Literal).
pub(super) const DELEGATE_WAVE_TOOL_NAME: &str = "delegate_wave";

/// Plan R9, Teil C: Ergebnis von `agents.catalog {query?, role?}` über den
/// sichtbaren Zielen des Aufrufers.
///
/// # Beschreibung
/// Zeigt nur, was der Aufrufer ohnehin delegieren darf (dieselbe
/// Sichtbarkeit wie Spawn, inklusive Plan-Modus) — kein Orakel. `role`
/// filtert exakt nach Organisationsrolle; `query` rankt wie `skills.search`
/// nach einfachen Token-Treffern (Name zählt doppelt, dann Beschreibung,
/// Skills, Rolle) und lässt Ziele ohne Treffer weg. Ohne `query` bleibt die
/// Namensreihenfolge.
///
/// Freigegebene Ziele, die gerade nicht starten können, stehen mit Grund
/// unter `unsuitable` und zählen nicht in `count`. Die Filter gelten für sie
/// nicht: von ihnen sind nur Name und Grund bekannt.
pub(super) fn agents_catalog_result(
    targets: &harw_extension_api::DelegationTargets,
    arguments: &serde_json::Value,
) -> ToolCallResult {
    let text_field = |name: &str| {
        arguments
            .get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_lowercase)
    };
    let role_filter = text_field("role");
    let tokens: Vec<String> = text_field("query")
        .map(|query| {
            query
                .split(|c: char| !c.is_alphanumeric())
                .filter(|token| !token.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut ranked: Vec<(usize, &DelegationTargetInfo)> = targets
        .targets
        .iter()
        .filter(|target| {
            role_filter
                .as_deref()
                .is_none_or(|role| target.role.eq_ignore_ascii_case(role))
        })
        .filter_map(|target| {
            if tokens.is_empty() {
                return Some((0, target));
            }
            let name = target.name.to_lowercase();
            let rest = format!(
                "{} {} {}",
                target.description.as_deref().unwrap_or_default(),
                target.skills.join(" "),
                target.role
            )
            .to_lowercase();
            let score: usize = tokens
                .iter()
                .map(|token| {
                    usize::from(name.contains(token.as_str())) * 2
                        + usize::from(rest.contains(token.as_str()))
                })
                .sum();
            (score > 0).then_some((score, target))
        })
        .collect();
    ranked.sort_by(|(left_score, left), (right_score, right)| {
        right_score
            .cmp(left_score)
            .then_with(|| left.name.cmp(&right.name))
    });
    let agents: Vec<serde_json::Value> = ranked
        .iter()
        .map(|(_, target)| {
            serde_json::json!({
                "name": target.name,
                "role": target.role,
                "description": target
                    .description
                    .as_deref()
                    .map(|text| one_line(text, 160)),
                "skills": target.skills,
                "profile": target.profile_summary,
                "read_only": target.read_only,
                "budget_tokens": target.budget_tokens,
                "source": if target.custom { "custom" } else { "built-in" },
                "kinds": target.task_kinds,
                "origin": target.origin.as_str(),
            })
        })
        .collect();
    let mut result = serde_json::json!({
        "count": agents.len(),
        "agents": agents,
    });
    if !targets.unsuitable.is_empty()
        && let Some(object) = result.as_object_mut()
    {
        object.insert(
            "unsuitable".to_owned(),
            serde_json::json!(targets.unsuitable),
        );
    }
    if targets.plan_mode
        && let Some(object) = result.as_object_mut()
    {
        object.insert(
            "note".to_owned(),
            serde_json::Value::String(
                "Plan-Modus: nur lesende Ziele; Schreib-/Ausführungsziele erst nach \
                 Planfreigabe."
                    .to_owned(),
            ),
        );
    }
    ToolCallResult::success(result)
}

/// A delegation that may start.
pub(super) struct DelegationStart {
    /// Exact spawn name of the chosen agent.
    pub(super) role: String,
    /// The arguments without the selection fields.
    pub(super) arguments: serde_json::Value,
    /// How the agent was chosen. `None` if the spawner does not list the
    /// target; the admission alone decides then.
    pub(super) selection: Option<SelectionRecord>,
}

/// Why a delegation call starts nothing.
struct DelegationRefusal {
    /// Fixed word for the log. The message may repeat text of the model.
    label: &'static str,
    /// The answer to the model.
    message: String,
    /// The right whose lack caused the refusal, to be recorded. `None` if
    /// nothing is missing that could be granted, or if that must not be told.
    missing: Option<MissingRights>,
}

impl DelegationRefusal {
    fn new(label: &'static str, message: impl Into<String>) -> Self {
        Self {
            label,
            message: message.into(),
            missing: None,
        }
    }

    fn of_selection(call_name: &ToolName, refusal: &SelectionRefusal) -> Self {
        let label = match refusal {
            SelectionRefusal::MissingRole { .. } => "missing-role",
            SelectionRefusal::NotOffered { .. } => "not-offered",
            SelectionRefusal::WithheldByPlanMode { .. } => "plan-mode",
            SelectionRefusal::Unsuitable { .. } => "unsuitable",
            SelectionRefusal::PreferSpecialist { .. } => "prefer-specialist",
            SelectionRefusal::NoMatch { .. } => "no-match",
        };
        // An unknown and a hidden name are both "not offered" and must leave
        // the same record. What plan mode holds back is no missing right.
        let missing = match refusal {
            SelectionRefusal::NotOffered { agent, .. } => Some(MissingRights {
                target: agent.clone(),
                target_not_granted: true,
                ..MissingRights::default()
            }),
            SelectionRefusal::Unsuitable { agent, .. } => Some(MissingRights {
                target: agent.clone(),
                ..MissingRights::default()
            }),
            SelectionRefusal::MissingRole { .. }
            | SelectionRefusal::WithheldByPlanMode { .. }
            | SelectionRefusal::PreferSpecialist { .. }
            | SelectionRefusal::NoMatch { .. } => None,
        };
        Self {
            missing,
            ..Self::new(label, selection_refusal_text(call_name, refusal))
        }
    }
}

/// What a delegation call asks for.
struct DelegationCall {
    /// The named agent, or the role of the child that `agent.message` resumes.
    agent: Option<String>,
    /// Whether an unlisted target is refused here (`agents.delegate`) or left
    /// to the admission (`transfer_to_*`, `agent.message`).
    strict: bool,
    /// Whether the agent is already known to be the role of an own finished
    /// child.
    resumed: bool,
    role: Option<TargetGroup>,
    task_kind: Option<String>,
    user_named: bool,
    /// The task text compared by the ranking; empty without a task field.
    task: String,
    /// The arguments without the selection fields.
    arguments: serde_json::Value,
}

impl DelegationCall {
    /// Reads and removes the selection fields of `arguments`. A `selection`
    /// field of the model is dropped unread.
    fn new(
        agent: Option<String>,
        strict: bool,
        resumed: bool,
        mut arguments: serde_json::Value,
    ) -> Self {
        let text = |field: &str| arguments.get(field).and_then(serde_json::Value::as_str);
        let role = match text("role") {
            Some(ROLE_ORCHESTRATOR) => Some(TargetGroup::Orchestrator),
            Some(ROLE_WORKER) => Some(TargetGroup::Worker),
            _ => None,
        };
        let task_kind = text("task_kind").map(str::to_owned);
        let user_named = matches!(
            arguments.get("user_named"),
            Some(serde_json::Value::Bool(true))
        );
        // Not `handoff_task_text`: its fallback to the whole JSON and the
        // appended `context` would rank words nobody wrote as the task.
        let task = HANDOFF_TASK_FIELDS
            .iter()
            .filter_map(|field| text(field))
            .find(|task| !task.trim().is_empty())
            .unwrap_or_default()
            .to_owned();
        if let Some(object) = arguments.as_object_mut() {
            for field in SELECTION_ARGUMENTS {
                object.remove(field);
            }
        }
        Self {
            agent,
            strict,
            resumed,
            role,
            task_kind,
            user_named,
            task,
            arguments,
        }
    }
}

/// `names` as they stand in a refusal; `keine` if there are none.
fn listed_targets(names: &[String]) -> String {
    if names.is_empty() {
        "keine".to_owned()
    } else {
        names.join(", ")
    }
}

/// The answer to the model for a delegation the selection refused. It names
/// only targets the caller sees anyway.
fn selection_refusal_text(call_name: &ToolName, refusal: &SelectionRefusal) -> String {
    match refusal {
        SelectionRefusal::MissingRole { candidates } => format!(
            "{call_name}: `role` ({ROLE_ORCHESTRATOR} oder {ROLE_WORKER}) oder `agent` angeben; \
             delegierbar sind: {}",
            listed_targets(candidates)
        ),
        SelectionRefusal::NotOffered { agent, candidates } => {
            crate::delegation_visibility::not_delegable_message(agent, candidates)
        }
        SelectionRefusal::WithheldByPlanMode { candidates, .. } => {
            crate::delegation_visibility::plan_mode_refusal(candidates)
        }
        SelectionRefusal::Unsuitable { agent, reason } => unsuitable_target_message(agent, reason),
        SelectionRefusal::PreferSpecialist { named, specialist } => {
            let start = if handoff_role(call_name).is_some() {
                format!("`{HANDOFF_PREFIX}{}`", specialist.agent)
            } else {
                format!(
                    "`{AGENTS_DELEGATE_TOOL}` mit `agent = \"{}\"`",
                    specialist.agent
                )
            };
            format!(
                "{call_name}: Es wurde nichts gestartet. '{named}' ist der allgemeine \
                 Orchestrator; für diesen Auftrag passt der Spezialist '{}' ({}). Rufe {start} \
                 auf. Oder wiederhole denselben Aufruf mit `task_kind = \"{MIXED_TASK_KIND}\"`, \
                 wenn der Auftrag mehrere Bereiche umfasst, oder mit `user_named = true`, nur \
                 wenn die Nutzerin genau diesen Agenten genannt hat.",
                specialist.agent,
                specialist.summary()
            )
        }
        SelectionRefusal::NoMatch {
            candidates,
            unsuitable,
        } => {
            let mut text = format!(
                "{call_name}: kein passendes Ziel für diesen Auftrag; delegierbar sind: {}",
                listed_targets(candidates)
            );
            if !unsuitable.is_empty() {
                let blocked: Vec<String> = unsuitable
                    .iter()
                    .map(|target| format!("{} ({})", target.name, target.reason))
                    .collect();
                text.push_str("; gerade ungeeignet: ");
                text.push_str(&blocked.join(", "));
            }
            text
        }
    }
}

/// The role of the own finished child that an unnamed call continues.
///
/// # Returns
/// `Ok(None)` without `continue_from`.
///
/// # Errors
/// The refusal for a value that is no child ID, or for a child that is not the
/// caller's own finished one (the text of
/// [`crate::child_handoff::HandoffLedger::prepare`]).
fn continued_role(
    session: &AgentSession,
    spawner: &dyn harw_extension_api::AgentSpawner,
    arguments: &serde_json::Value,
) -> Result<Option<String>, DelegationRefusal> {
    let id = match arguments.get("continue_from") {
        None | Some(serde_json::Value::Null) => return Ok(None),
        Some(value) => value
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                DelegationRefusal::new(
                    "continuation",
                    "continue_from: erwartet die ID eines eigenen Kindes",
                )
            })?,
    };
    spawner
        .resumable_child_role(session.id(), id)
        .map(Some)
        .ok_or_else(|| {
            DelegationRefusal::new(
                "continuation",
                format!(
                    "continue_from: [HARW-CONT-001] kein eigenes, beendetes Kind mit der ID {id} \
                     (nur solche Kinder lassen sich fortsetzen)"
                ),
            )
        })
}

/// Whether `arguments` continue an own finished child of exactly the role
/// `agent`. An unverified ID counts as no continuation.
fn continues_child_of(
    session: &AgentSession,
    spawner: &dyn harw_extension_api::AgentSpawner,
    arguments: &serde_json::Value,
    agent: &str,
) -> bool {
    matches!(
        continued_role(session, spawner, arguments),
        Ok(Some(role)) if role == agent
    )
}

/// Chooses the agent of a delegation call.
///
/// # Description
/// 1. A continuation of an own finished child keeps its role without a
///    ranking. Only a verified one counts; it passes every other check.
/// 2. A target whose `transfer_to_<name>` the activation denies is refused
///    before anything about it is revealed.
/// 3. [`select_target`] decides. A named agent is never replaced, a generic
///    orchestrator is sent back once if a specialist fits.
///
/// # Returns
/// The spawn name and its record; no record if the spawner does not list the
/// target and the admission has to decide.
fn choose_target(
    session: &AgentSession,
    plan_mode: bool,
    call_name: &ToolName,
    call: &DelegationCall,
) -> Result<(String, Option<SelectionRecord>), DelegationRefusal> {
    let denied = |agent: &str| {
        session
            .activation()
            .explicitly_denies_tool(&ToolName::new(format!("{HANDOFF_PREFIX}{agent}")))
    };
    let spawner = session.registry().spawner();
    let (agent, continued) = match &call.agent {
        Some(agent) => (Some(agent.clone()), call.resumed),
        None => {
            let role = match spawner {
                Some(spawner) => continued_role(session, spawner.as_ref(), &call.arguments)?,
                None => None,
            };
            let continued = role.is_some();
            (role, continued)
        }
    };
    if agent.as_deref().is_some_and(denied) {
        return Err(DelegationRefusal::new(
            "denied",
            "Delegation target is unavailable in this session",
        ));
    }
    let continued = continued
        || match (agent.as_deref(), spawner) {
            (Some(agent), Some(spawner)) => {
                continues_child_of(session, spawner.as_ref(), &call.arguments, agent)
            }
            _ => false,
        };
    let targets = match (session_delegation_targets(session, plan_mode), &agent) {
        (Some(Ok(targets)), _) => targets,
        // Without a projection the admission stays the authority.
        (Some(Err(_)), Some(agent)) if !call.strict => return Ok((agent.clone(), None)),
        (Some(Err(error)), _) => {
            return Err(DelegationRefusal::new("unavailable", error.to_string()));
        }
        (None, Some(agent)) => return Ok((agent.clone(), None)),
        (None, None) => {
            return Err(DelegationRefusal::new(
                "no-spawner",
                format!("{call_name}: kein Agent-Spawner in dieser Sitzung"),
            ));
        }
    };
    if continued
        && let Some(target) = agent.as_deref().and_then(|agent| targets.get(agent))
    {
        return Ok((
            target.name.clone(),
            Some(SelectionRecord::continued(target)),
        ));
    }
    let request = SelectionRequest {
        agent: agent.as_deref(),
        // The role only matters without a name.
        role: call.role.filter(|_| agent.is_none()),
        task_kind: call.task_kind.as_deref(),
        user_named: call.user_named,
        task: &call.task,
    };
    match (select_target(&targets, &request), agent) {
        (Ok(record), None) => {
            // The generic ranker can fall back to words even when a kind
            // was supplied. An automatic handoff must not silently change
            // that kind. Check the chosen roster entry, not the record:
            // recorded_kind accepts vocabulary from *any* visible group.
            if let Some(kind) = call.task_kind.as_deref().map(|kind| kind.trim().to_lowercase())
                && !kind.is_empty()
                && kind != MIXED_TASK_KIND
                && !targets.get(&record.agent).is_some_and(|target| {
                    target.origin == record.origin
                        && TargetGroup::of_role_label(&target.role) == call.role
                        && target.task_kinds.iter().any(|k| k.trim().to_lowercase() == kind)
                })
            {
                return Err(DelegationRefusal::new(
                    "task-kind-mismatch",
                    format!(
                        "{call_name}: Kein passendes Ziel für diese Rolle und Aufgabenart. \
                         Auftrag und Zuständigkeit mit der UIA klären."
                    ),
                ));
            }
            Ok((record.agent.clone(), Some(record)))
        }
        (Ok(record), Some(_)) => Ok((record.agent.clone(), Some(record))),
        (Err(SelectionRefusal::NotOffered { .. }), Some(agent)) if !call.strict => {
            Ok((agent, None))
        }
        (Err(refusal), _) => Err(DelegationRefusal::of_selection(call_name, &refusal)),
    }
}

/// Plan R9, Teil C: die Delegationsziele der Session ohne die, deren
/// `transfer_to_<name>` die Aktivierung ausdrücklich abschaltet (etwa
/// `forbidden = ["transfer_to_executor"]` des Matrix-Game-Masters).
///
/// # Beschreibung
/// Ein abgeschaltetes Ziel bleibt so auch über `agents.delegate`,
/// `agents.catalog` und den Kontextblock unerreichbar — sonst wäre das
/// Einzelwerkzeug-Verbot über das Sammelwerkzeug umgehbar. Auch unter den
/// ungeeigneten Zielen wird es nicht genannt.
pub(super) fn session_delegation_targets(
    session: &AgentSession,
    plan_mode: bool,
) -> Option<Result<harw_extension_api::DelegationTargets, harw_extension_api::DelegationUnavailable>>
{
    let spawner = session.registry().spawner()?;
    let activation = session.activation();
    let disabled = |name: &str| {
        activation.explicitly_denies_tool(&ToolName::new(format!("{HANDOFF_PREFIX}{name}")))
    };
    Some(
        spawner
            .delegation_targets(session.id(), plan_mode)
            .map(|mut targets| {
                targets.targets.retain(|target| !disabled(&target.name));
                targets
                    .withheld_by_plan_mode
                    .retain(|target| !disabled(&target.name));
                targets.unsuitable.retain(|target| !disabled(&target.name));
                targets
            }),
    )
}

/// Plan R9, Teil C/E1: der Delegationsschritt eines Werkzeugaufrufs im
/// Turn-Loop.
///
/// # Returns
/// `(start, lokales_ergebnis)`:
/// - `(Some(start), None)`: spawnen wie `transfer_to_<rolle>` (auch
///   `agents.delegate` und `agent.message` an ein beendetes eigenes Kind,
///   Runde 9 E3). [`choose_target`] hat das Ziel gewählt; der Datensatz dazu
///   liegt in [`DelegationStart::selection`].
/// - `(None, Some(ergebnis))`: sofort als Werkzeugergebnis beantworten —
///   `agents.catalog`, ein `agents.delegate` ohne `agent` und `role`, ein
///   nicht delegierbares oder ungeeignetes Ziel, der Verweis vom allgemeinen
///   Orchestrator an einen Spezialisten oder die Plan-Modus-Ablehnung.
/// - `(None, None)`: kein Delegationsaufruf; normale Ausführung.
pub(super) fn delegation_step(
    session: &AgentSession,
    call: &ToolCall,
) -> (Option<DelegationStart>, Option<ToolCallResult>) {
    let plan_mode = session.mode() == crate::mode::InteractionMode::Plan;
    if crate::child_approval::is_generated_delegation_tool(&call.name) {
        // The registered tool owns this name, including while its source is
        // disabled or disconnected.
        if registry_owns_tool_name(session, &call.name) {
            return (None, None);
        }
        if session.activation().explicitly_denies_tool(&call.name) {
            return (
                None,
                Some(ToolCallResult::error(
                    "Delegation tool is unavailable in this session".to_owned(),
                )),
            );
        }
    }
    if call.name.as_str() == AGENTS_CATALOG_TOOL && find_executor(session, &call.name).is_none() {
        let result = match session_delegation_targets(session, plan_mode) {
            Some(Ok(targets)) if generated_delegation_tool_available(session, &call.name) => {
                agents_catalog_result(&targets, &call.arguments)
            }
            Some(Ok(_)) => ToolCallResult::error(
                "agents.catalog: Werkzeug ist für diese Sitzung nicht verfügbar".to_owned(),
            ),
            Some(Err(error)) => ToolCallResult::error(error.to_string()),
            None => ToolCallResult::error(
                "agents.catalog: kein Agent-Spawner in dieser Sitzung".to_owned(),
            ),
        };
        return (None, Some(result));
    }
    let request = if let Some(role) = handoff_role(&call.name) {
        DelegationCall::new(Some(role), false, false, call.arguments.clone())
    } else if call.name.as_str() == AGENTS_DELEGATE_TOOL
        && find_executor(session, &call.name).is_none()
    {
        let agent = call
            .arguments
            .get("agent")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|agent| !agent.is_empty())
            .map(str::to_owned);
        DelegationCall::new(agent, true, false, call.arguments.clone())
    } else if let Some((role, arguments)) = message_resume_handoff(session, call) {
        DelegationCall::new(Some(role), false, true, arguments)
    } else {
        return (None, None);
    };
    let (role, selection) = match choose_target(session, plan_mode, &call.name, &request) {
        Ok(chosen) => chosen,
        Err(refusal) => {
            tracing::info!(refusal = refusal.label, "turn_loop.delegation_refused");
            if let (Some(missing), Some(spawner)) = (refusal.missing, session.registry().spawner())
            {
                // The id is looked up below, together with what is missing.
                let _ = spawner.record_missing_rights(session.id(), Some(&call.id), missing);
            }
            let result = ToolCallResult::error(refusal.message);
            return (None, Some(with_missing_rights(result, session, &call.id)));
        }
    };
    let arguments = request.arguments;
    if let Some(result) = background_only_refusal(session, &arguments) {
        tracing::info!(role = %role, "turn_loop.delegation_background_only_refused");
        return (None, Some(result));
    }
    (
        Some(DelegationStart {
            role,
            arguments,
            selection,
        }),
        None,
    )
}
