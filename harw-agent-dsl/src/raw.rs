//! Roh geparste TOML-Struktur einer Agentendefinition (§8 DSL-Spec).
//!
//! Dieses Modul enthält [`RawAgentDefinition`], die direkte Spiegelung einer
//! TOML-Definitionsdatei. Die Struktur ist noch nicht auf ID-Konsistenz,
//! Versions-Kompatibilität oder Authority-Monotonie geprüft.
//!
//! # Schlüsseltypen
//! - [`RawAgentDefinition`] — TOML-nahe, ungeparste Definition
//! - [`RawMixin`] — Mixin-Deklaration (aktuell als Alias für [`DefinitionRef`])
//! - [`RawPatch`] — Patch-Deklaration (aktuell als Alias für [`toml::Table`])
//!
//! # Verantwortlichkeit
//! Dieses Modul besitzt nur die Deserialisierung; Validierung und Auflösung
//! sind Aufgaben von `parse.rs` bzw. `resolve.rs`.
//!
//! # Nebenläufigkeit
//! `RawAgentDefinition` ist `Send + Sync` und klonierbar.

use serde::{Deserialize, Serialize};

use crate::error::{DiagLocation, DslError};
use crate::ids::{DefinitionId, DefinitionRef, Version};
use crate::persona::PersonaDefinition;
use crate::roles::AgentRoleId;

/// Direktes TOML-Abbild einer Agentendefinitions-Datei (§8).
///
/// # Beschreibung
/// Enthält alle Felder einer `.toml`-Definition in ihrer rohen Form.
/// Unbekannte Felder (wie `[work]`, `[context]`, `[tools]`) werden in der
/// Tabelle `tables` gesammelt. Patch-Operationen landen in `patch`.
///
/// # Argumente
/// Keine — wird via `serde` deserialisiert.
///
/// # Fehler
/// Keine direkt; Fehler entstehen beim Aufruf von [`crate::parse::parse_toml`].
///
/// # Beispiele
/// ```rust,no_run
/// use harw_agent_dsl::parse::parse_toml;
///
/// let src = r#"
/// schema = "harwness.agent/v1"
/// id = "harwness.agent.test@1"
/// version = "1.0.0"
/// role = "worker"
/// specialization = "test-worker"
/// "#;
/// let raw = parse_toml(src).unwrap();
/// assert_eq!(raw.schema, "harwness.agent/v1");
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawAgentDefinition {
    /// Schema-Bezeichner der Definition, z. B. `"harwness.agent/v1"`.
    pub schema: String,

    /// Eindeutige namensraum-ID dieser Definition (§5).
    pub id: DefinitionId,

    /// Vollständige semantische Version dieser Definition.
    pub version: Version,

    /// Optionale Basis-Definition (§6, `extends`).
    #[serde(default)]
    pub extends: Option<DefinitionRef>,

    /// Geordnete Liste von Mixins (§6).
    #[serde(default)]
    pub mixins: Vec<DefinitionRef>,

    /// Autoritative Rolle dieses Agenten (§3).
    pub role: AgentRoleId,

    /// Spezialisierungsbezeichner, der das Arbeitsvertrag bestimmt (§10).
    pub specialization: String,

    /// Optionaler menschenlesbarer Name.
    #[serde(default)]
    pub name: Option<String>,

    /// Optionale Beschreibung der Aufgabe dieses Agenten.
    #[serde(default)]
    pub description: Option<String>,

    /// Standard-Reasoning-Effort für diesen Agenten, sofern nicht durch eine
    /// spezifischere Quelle überschrieben. `None` = keine Aussage dieser
    /// Definition.
    ///
    /// Bewusst als undurchsichtiger `String` geführt und nicht als
    /// `harw_types::ReasoningEffort` — analog zu `BudgetSpec::effort_cap`
    /// (`harw-agent-dsl/src/executable.rs`): die DSL-Crate darf keine
    /// Kopplung an Runtime-Typen aufbauen (`harw-agent-dsl` hängt nicht von
    /// `harw-types` ab). Die Übersetzung in den Effort-Typ ist Aufgabe des
    /// Konsumenten und muss dort fail-closed erfolgen (unbekanntes Label →
    /// Ablehnung, kein stiller Default). Diese Auflösung — und die Rangfolge
    /// gegenüber Provider-/Modell-Ebene — ist NICHT Teil dieser Änderung.
    #[serde(default)]
    pub reasoning_effort: Option<String>,

    /// Skills, deren Instruktionsfragmente dieser Agent beim Start erhält
    /// (erstklassiges Top-Level-Feld, nicht Teil von [`Self::tables`]).
    ///
    /// Namen: `[a-z0-9-]`, 1–64 Zeichen, keine Duplikate — geprüft beim
    /// Auflösen ([`crate::resolve::resolve_definition`]), nicht beim Parsen.
    /// Vererbung über `extends`/Mixins/Schichten ist eine Vereinigung mit
    /// Duplikat-Entfernung; Details in [`crate::skills`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,

    /// Optional declaration belonging to this UIA definition alone. It
    /// replaces an inherited persona as a whole; `[patch.persona]` changes
    /// single inherited fields instead (see [`crate::persona`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<PersonaDefinition>,

    /// Alle weiteren TOML-Tabellen (z. B. `[work]`, `[context]`, `[tools]`).
    /// Compiler-Erweiterungen deserialisieren diese Felder später.
    #[serde(flatten)]
    pub tables: toml::Table,

    /// Patch-Operationen aus `[patch.*]`-Sektionen (§7).
    #[serde(default)]
    pub patch: toml::Table,
}

impl RawAgentDefinition {
    /// The `[patch.persona]` table, which inherits a persona explicitly.
    pub(crate) fn persona_patch(&self) -> Option<&toml::Value> {
        self.patch.get(PERSONA_KEY)
    }

    /// Whether this definition says anything about persona.
    pub(crate) fn states_persona(&self) -> bool {
        self.persona.is_some() || self.persona_patch().is_some()
    }

    pub(crate) fn validate_persona_source(&self) -> Result<(), DslError> {
        if self.states_persona()
            && (self.role != AgentRoleId::UserInterface
                || self.schema != crate::resolve::AGENT_SCHEMA)
        {
            return Err(persona_error(
                &self.id,
                "persona",
                "only a user-interface agent can declare persona",
            ));
        }
        if has_untyped_persona(&self.tables) || has_misplaced_persona(&self.patch) {
            return Err(persona_error(
                &self.id,
                "persona",
                "declare persona as a top-level typed table; metadata is unsupported",
            ));
        }
        if let Some(patch) = self.persona_patch() {
            if self.persona.is_some() {
                return Err(persona_error(
                    &self.id,
                    "patch.persona",
                    "declare the whole persona or patch the inherited one, not both",
                ));
            }
            crate::persona::patch::validate(patch).map_err(|fault| fault.into_error(&self.id))?;
        }
        Ok(())
    }
}

/// Key of the persona table, both at the top level and under `[patch]`.
pub(crate) const PERSONA_KEY: &str = "persona";

pub(crate) fn has_untyped_persona(tables: &toml::Table) -> bool {
    tables.contains_key(PERSONA_KEY) || has_misplaced_persona(tables)
}

/// Persona hidden behind a dotted key or in `metadata`.
fn has_misplaced_persona(tables: &toml::Table) -> bool {
    let persona_key = |key: &String| key == PERSONA_KEY || key.starts_with("persona.");
    tables.keys().any(|key| key.starts_with("persona."))
        || tables
            .get("metadata")
            .and_then(toml::Value::as_table)
            .is_some_and(|table| table.keys().any(persona_key))
        || tables
            .keys()
            .any(|key| key == "metadata.persona" || key.starts_with("metadata.persona."))
}

pub(crate) fn persona_error(id: &DefinitionId, path: &str, reason: &'static str) -> DslError {
    DslError::InvalidPersona {
        of: Box::new(id.clone()),
        reason,
        location: DiagLocation::field(path),
    }
}

/// Mixin-Deklaration: Alias für [`DefinitionRef`] für semantische Klarheit.
pub type RawMixin = DefinitionRef;

/// Patch-Deklaration: freie TOML-Tabelle mit Merge-Operationen (§7).
pub type RawPatch = toml::Table;

#[cfg(test)]
mod tests {
    use crate::parse::parse_toml;
    use crate::test_support::{TestError, TestResult};

    #[test]
    fn test_parse_minimal_toml() -> TestResult {
        let src = r#"
schema = "harwness.agent/v1"
id = "harwness.agent.test-min@1"
version = "1.0.0"
role = "worker"
specialization = "focused-pure-coding"
"#;
        let raw = parse_toml(src)?;
        assert_eq!(raw.schema, "harwness.agent/v1");
        assert_eq!(raw.role, crate::roles::AgentRoleId::Worker);
        assert_eq!(raw.specialization, "focused-pure-coding");
        assert!(raw.extends.is_none());
        assert!(raw.mixins.is_empty());
        Ok(())
    }

    #[test]
    fn test_parse_full_example() -> TestResult {
        // Vollständiges Beispiel aus §8 der DSL-Spec
        let src = r#"
schema = "harwness.agent/v1"
id = "harwness.agent.focused-pure-coding@1"
version = "1.0.0"

extends = { id = "harwness.agent.worker-base@1" }

name = "Focused Pure Coding Task Agent"
description = "Implements one bounded coding task without redesigning architecture."

role = "worker"
specialization = "focused-pure-coding"

[compatibility]
min_harwness = "0.1.0"

[binding]
required = "plan-node"
requires_parent_orchestrator = true

[work]
mode = "implementation"
may_research_web = false
may_change_plan = false
may_change_architecture = false
may_spawn_agents = false
may_invoke_agent_tools = true

[context]
policy = "harwness.context.focused-worker@1"
budget_tokens = 18000
include_full_transcript = false
load_details = "on-demand"

[limits]
max_tool_calls = 40
max_agent_tool_calls = 4
max_wall_time_seconds = 1800
"#;
        let raw = parse_toml(src)?;
        assert_eq!(raw.id.name, "focused-pure-coding");
        assert_eq!(raw.id.namespace, "harwness");
        assert_eq!(raw.version.0.major, 1);
        assert!(raw.extends.is_some());
        assert_eq!(raw.name.as_deref(), Some("Focused Pure Coding Task Agent"));
        Ok(())
    }

    #[test]
    fn test_skills_is_first_class_field_not_in_tables() -> TestResult {
        let src = r#"
schema = "harwness.agent/v1"
id = "harwness.agent.test-min@1"
version = "1.0.0"
role = "worker"
specialization = "focused-pure-coding"
skills = ["code-review", "rust"]
"#;
        let raw = parse_toml(src)?;
        assert_eq!(raw.skills, ["code-review", "rust"]);
        assert!(!raw.tables.contains_key("skills"));
        Ok(())
    }

    #[test]
    fn test_skills_absent_defaults_to_empty() -> TestResult {
        let src = r#"
schema = "harwness.agent/v1"
id = "harwness.agent.test-min@1"
version = "1.0.0"
role = "worker"
specialization = "focused-pure-coding"
"#;
        let raw = parse_toml(src)?;
        assert!(raw.skills.is_empty());
        Ok(())
    }

    #[test]
    fn test_skills_rejects_non_string_entries() {
        let src = r#"
schema = "harwness.agent/v1"
id = "harwness.agent.test-min@1"
version = "1.0.0"
role = "worker"
specialization = "focused-pure-coding"
skills = [1]
"#;
        assert!(parse_toml(src).is_err());
    }

    #[test]
    fn test_reasoning_effort_absent_is_none() -> TestResult {
        let src = r#"
schema = "harwness.agent/v1"
id = "harwness.agent.test-min@1"
version = "1.0.0"
role = "worker"
specialization = "focused-pure-coding"
"#;
        let raw = parse_toml(src)?;
        assert!(raw.reasoning_effort.is_none());
        Ok(())
    }

    #[test]
    fn test_reasoning_effort_set_is_read_as_opaque_string() -> TestResult {
        let src = r#"
schema = "harwness.agent/v1"
id = "harwness.agent.test-min@1"
version = "1.0.0"
role = "worker"
specialization = "focused-pure-coding"
reasoning_effort = "high"
"#;
        let raw = parse_toml(src)?;
        assert_eq!(raw.reasoning_effort.as_deref(), Some("high"));
        Ok(())
    }

    #[test]
    fn test_reasoning_effort_rejects_non_string_toml_value() -> TestResult {
        // `reasoning_effort` is a typed `Option<String>` field on this raw
        // struct (unlike `BudgetSpec::effort_cap`, which is read leniently
        // from a free `toml::Table`) — a non-string TOML value is a hard
        // deserialization error. A syntactically valid but semantically
        // unknown label (e.g. `"ultra"`) is deliberately NOT rejected here;
        // fail-closed label validation is the consumer's job (a later wave).
        let src = r#"
schema = "harwness.agent/v1"
id = "harwness.agent.test-min@1"
version = "1.0.0"
role = "worker"
specialization = "focused-pure-coding"
reasoning_effort = 3
"#;
        let Err(error) = parse_toml(src) else {
            return Err(TestError::Unexpected("Err erwartet".into()));
        };
        let message = error.to_string();
        assert!(
            message.contains("reasoning_effort") || message.to_lowercase().contains("string"),
            "unexpected error message: {message}"
        );
        Ok(())
    }

    #[test]
    fn test_reasoning_effort_accepts_unknown_label_at_this_layer() -> TestResult {
        // Demonstrates the deliberate design: an unrecognized effort label
        // parses successfully here because validation is deferred to the
        // consumer (see doc comment on `RawAgentDefinition::reasoning_effort`).
        let src = r#"
schema = "harwness.agent/v1"
id = "harwness.agent.test-min@1"
version = "1.0.0"
role = "worker"
specialization = "focused-pure-coding"
reasoning_effort = "not-a-real-effort-level"
"#;
        let raw = parse_toml(src)?;
        assert_eq!(
            raw.reasoning_effort.as_deref(),
            Some("not-a-real-effort-level")
        );
        Ok(())
    }
}
