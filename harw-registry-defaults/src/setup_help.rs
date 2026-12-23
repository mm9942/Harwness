//! Die befristete Einrichtungshilfe vor der ersten UIA-Auswahl.
//!
//! # Verantwortung
//! Lädt `agents/setup/setup-help.toml`, prüft sie fail-closed und liefert dem
//! CLI-Bootstrap Systemprompt, Werkzeugspezifikationen und Grenzen. Die
//! Schleife selbst, die Prüfung der Vorschläge gegen den lokalen Stand und
//! der einzige Schreibweg (der bestätigte Einrichtungsdialog) liegen in
//! `harw-cli/src/uia_bootstrap`.
//!
//! # Keine startbare Rolle
//! Die Einrichtungshilfe steht nicht in `role_names::ALL`, hat kein
//! `RegistryProfile` und ist nicht delegierbar. Ihre Werkzeugnamen sind
//! außerhalb dieses Moduls unbekannt: `tool_permission` liefert `None`, und
//! keine Freigabeliste kennt sie.
//!
//! # Fehler
//! [`SetupHelpRole::load`] scheitert, sobald die Definition mehr oder anderes
//! erlaubt als vorgesehen. Meldungen von [`SetupHelpRole::parse_call`] sind
//! feste Texte ohne Argumentinhalt.

use std::collections::{BTreeMap, BTreeSet};

use harw_agent_dsl::ExecutableAgentIr;
use harw_agent_dsl::error::DslError;
use harw_extension_api::{ToolCall, ToolName, ToolSpec};
use harw_tools::FunctionToolSpec;
use harw_tools::schema_helpers::{strict_object_schema, string_property};
use serde::Deserialize;
use time::OffsetDateTime;

use crate::embedded_agents::{SETUP_HELP_NAME, builtin_setup_help_ir};
use crate::error::{RegistryDefaultsError, RegistryDefaultsResult};

/// Liest den Einrichtungsstand.
pub const SETUP_STATUS: &str = "setup.status";

/// Merkt einen Vorschlag für eine neue UIA vor.
pub const SETUP_PROPOSE_UIA: &str = "setup.propose_uia";

/// Merkt eine der installierten UIAs als Vorschlag vor.
pub const SETUP_PROPOSE_SELECTION: &str = "setup.propose_selection";

/// Die vollständige Werkzeugoberfläche der Einrichtungshilfe.
pub const SETUP_HELP_TOOLS: &[&str] = &[SETUP_STATUS, SETUP_PROPOSE_UIA, SETUP_PROPOSE_SELECTION];

/// Systemprompt der Einrichtungshilfe.
const SETUP_HELP_PROMPT: &str = include_str!("../knowledge/roles/setup-help.md");

/// Harte Obergrenze der Modell-Tokens; die TOML-Datei kann nur verengen.
const MAX_TOKENS: u64 = 40_000;

/// Harte Obergrenze der Werkzeugaufrufe; die TOML-Datei kann nur verengen.
const MAX_TOOL_CALLS: u32 = 16;

/// Harte Obergrenze der Modellzeit in Sekunden; die TOML-Datei kann nur verengen.
const MAX_WALL_SECS: u64 = 600;

/// Warum der Bootstrap Hilfe anbietet; bestimmt das Vorschlagswerkzeug.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupHelpSituation {
    /// Es gibt keine UIA-Definition; eine neue wird eingerichtet.
    NoDefinition,
    /// Mehrere Definitionen sind installiert; eine wird ausgewählt.
    SeveralDefinitions,
}

/// Die geltenden Grenzen eines Hilfegesprächs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupHelpLimits {
    /// Modell-Tokens über das ganze Gespräch.
    pub max_tokens: u64,
    /// Werkzeugaufrufe über das ganze Gespräch.
    pub max_tool_calls: u32,
    /// Aufsummierte Modellzeit in Sekunden.
    pub max_wall_secs: u64,
}

/// Ein vorgemerkter Vorschlag für eine neue UIA (ungeprüfter Modelltext).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiaProposal {
    /// Anzeigename.
    pub name: String,
    /// Selbstverständnis; `None` = neutraler Standard.
    #[serde(default)]
    pub identity: Option<String>,
    /// Ton und Persönlichkeit; `None` = neutraler Standard.
    #[serde(default)]
    pub personality: Option<String>,
}

/// Argumente von [`SETUP_PROPOSE_SELECTION`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectionArgs {
    definition_id: String,
}

/// Ein zulässiger Werkzeugaufruf der Einrichtungshilfe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupHelpCall {
    /// [`SETUP_STATUS`].
    Status,
    /// [`SETUP_PROPOSE_UIA`].
    ProposeUia(UiaProposal),
    /// [`SETUP_PROPOSE_SELECTION`] mit der ungeprüften Definitions-ID.
    ProposeSelection(String),
}

/// Die geprüfte Einrichtungshilfe für eine [`SetupHelpSituation`].
#[derive(Debug, Clone)]
pub struct SetupHelpRole {
    tools: Vec<ToolSpec>,
    limits: SetupHelpLimits,
}

impl SetupHelpRole {
    /// Lädt und prüft die eingebaute Definition.
    ///
    /// # Errors
    /// Fehler aus [`builtin_setup_help_ir`] sowie
    /// [`RegistryDefaultsError::AgentDefinition`], wenn Werkzeugliste,
    /// Spawn-Tiefe, Pausenverbot oder Budget nicht der festen Vorgabe
    /// entsprechen.
    pub fn load(situation: SetupHelpSituation) -> RegistryDefaultsResult<Self> {
        let ir = ExecutableAgentIr::from(&builtin_setup_help_ir(OffsetDateTime::now_utc())?);
        let limits = checked_limits(&ir)?;
        let proposal = match situation {
            SetupHelpSituation::NoDefinition => propose_uia_spec(),
            SetupHelpSituation::SeveralDefinitions => propose_selection_spec(),
        };
        Ok(Self {
            tools: vec![status_spec(), proposal],
            limits,
        })
    }

    /// Der Systemprompt (`knowledge/roles/setup-help.md`).
    #[must_use]
    pub fn system_prompt(&self) -> &'static str {
        SETUP_HELP_PROMPT
    }

    /// Die in dieser Situation angebotenen Werkzeuge.
    #[must_use]
    pub fn tools(&self) -> &[ToolSpec] {
        &self.tools
    }

    /// Die geltenden Grenzen.
    #[must_use]
    pub fn limits(&self) -> SetupHelpLimits {
        self.limits
    }

    /// Prüft Name und Form eines Aufrufs; der Inhalt bleibt ungeprüft.
    ///
    /// # Errors
    /// Ein fester Text, wenn das Werkzeug nicht angeboten ist oder die
    /// Argumente nicht dem Schema entsprechen.
    pub fn parse_call(&self, call: &ToolCall) -> Result<SetupHelpCall, &'static str> {
        const INVALID: &str = "Ungültige Argumente; es wurde nichts vorgemerkt.";
        let name = call.name.as_str();
        if !self.tools.iter().any(|tool| tool.name() == name) {
            return Err("Dieses Werkzeug steht in der Einrichtungshilfe nicht zur Verfügung.");
        }
        match name {
            SETUP_STATUS => {
                let empty = call.arguments.is_null()
                    || call
                        .arguments
                        .as_object()
                        .is_some_and(serde_json::Map::is_empty);
                if empty {
                    Ok(SetupHelpCall::Status)
                } else {
                    Err(INVALID)
                }
            }
            SETUP_PROPOSE_UIA => serde_json::from_value(call.arguments.clone())
                .map(SetupHelpCall::ProposeUia)
                .map_err(|_| INVALID),
            SETUP_PROPOSE_SELECTION => {
                serde_json::from_value::<SelectionArgs>(call.arguments.clone())
                    .map(|args| SetupHelpCall::ProposeSelection(args.definition_id))
                    .map_err(|_| INVALID)
            }
            _ => Err(INVALID),
        }
    }
}

/// Prüft die gesenkte Definition gegen die feste Vorgabe und klemmt das Budget.
fn checked_limits(ir: &ExecutableAgentIr) -> RegistryDefaultsResult<SetupHelpLimits> {
    let surface = ir.tool_surface();
    let admitted: BTreeSet<&str> = surface.admitted().iter().map(String::as_str).collect();
    let expected: BTreeSet<&str> = SETUP_HELP_TOOLS.iter().copied().collect();
    if admitted != expected {
        return Err(rejected("die Werkzeugliste weicht von der Vorgabe ab"));
    }
    if surface
        .forbidden()
        .iter()
        .any(|tool| expected.contains(tool.as_str()))
    {
        return Err(rejected("ein vorgesehenes Werkzeug ist verboten"));
    }
    if ir.spawn_contract().max_depth() != Some(0) {
        return Err(rejected("max_depth muss 0 sein"));
    }
    if ir.lifecycle_machine().allow_pause() {
        return Err(rejected("allow_pause muss false sein"));
    }
    let budget = ir.spawn_contract().budget();
    let (Some(max_tokens), Some(max_tool_calls), Some(max_wall_secs)) = (
        budget.and_then(|budget| budget.max_tokens()),
        budget.and_then(|budget| budget.max_tool_calls()),
        budget.and_then(|budget| budget.max_wall_secs()),
    ) else {
        return Err(rejected("[spawn.budget] ist unvollständig"));
    };
    Ok(SetupHelpLimits {
        max_tokens: max_tokens.min(MAX_TOKENS),
        max_tool_calls: max_tool_calls.min(MAX_TOOL_CALLS),
        max_wall_secs: max_wall_secs.min(MAX_WALL_SECS),
    })
}

fn rejected(reason: &str) -> RegistryDefaultsError {
    RegistryDefaultsError::AgentDefinition {
        name: SETUP_HELP_NAME.to_owned(),
        source: Box::new(DslError::Parse(reason.to_owned())),
    }
}

fn status_spec() -> ToolSpec {
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(SETUP_STATUS),
        description: "Zeigt den lokalen Einrichtungsstand als feste Prüfergebnisse und die \
                      installierten UIA-IDs. Liest nur; es wird nichts gespeichert. `unknown` \
                      heißt nicht geprüft."
            .to_owned(),
        parameters: strict_object_schema(BTreeMap::new(), &[]),
        strict: true,
    })
}

fn propose_uia_spec() -> ToolSpec {
    let mut props = BTreeMap::new();
    props.insert(
        "name".to_owned(),
        string_property("Von der Nutzerin gewünschter Anzeigename, eine Zeile."),
    );
    props.insert(
        "identity".to_owned(),
        string_property(
            "Selbstverständnis der UIA, eine Zeile, höchstens 1000 Zeichen; ohne Angabe neutral.",
        ),
    );
    props.insert(
        "personality".to_owned(),
        string_property(
            "Ton und Persönlichkeit, eine Zeile, höchstens 1000 Zeichen; ohne Angabe neutral.",
        ),
    );
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(SETUP_PROPOSE_UIA),
        description: "Merkt einen Vorschlag für eine neue UIA vor. Es wird nichts gespeichert \
                      oder aktiviert; der Mensch prüft den Vorschlag danach im \
                      Einrichtungsdialog. Ein neuer Vorschlag ersetzt den alten."
            .to_owned(),
        parameters: strict_object_schema(props, &["name"]),
        strict: true,
    })
}

fn propose_selection_spec() -> ToolSpec {
    let mut props = BTreeMap::new();
    props.insert(
        "definition_id".to_owned(),
        string_property("Genau eine der IDs aus `uia_candidates` von setup.status."),
    );
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(SETUP_PROPOSE_SELECTION),
        description: "Merkt eine installierte UIA als Vorschlag für die Auswahl vor. Es wird \
                      nichts gespeichert oder aktiviert; der Mensch wählt danach selbst. Ein \
                      neuer Vorschlag ersetzt den alten."
            .to_owned(),
        parameters: strict_object_schema(props, &["definition_id"]),
        strict: true,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::authority::tool_permission;
    use crate::profile::profile_for_role;
    use crate::test_support::TestResult;
    use crate::tool_index::lint_tool_spec;

    fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: harw_types::ToolCallId::new(),
            name: ToolName::new(name),
            arguments,
        }
    }

    #[test]
    fn test_each_situation_offers_status_and_one_proposal_tool() -> TestResult {
        for (situation, proposal) in [
            (SetupHelpSituation::NoDefinition, SETUP_PROPOSE_UIA),
            (
                SetupHelpSituation::SeveralDefinitions,
                SETUP_PROPOSE_SELECTION,
            ),
        ] {
            let role = SetupHelpRole::load(situation)?;
            let names: Vec<&str> = role.tools().iter().map(ToolSpec::name).collect();
            assert_eq!(names, [SETUP_STATUS, proposal]);
            for spec in role.tools() {
                assert!(lint_tool_spec(spec).is_empty(), "{}", spec.name());
                for verb in ["write", "apply", "commit", "approve", "activate"] {
                    assert!(!spec.name().contains(verb), "{}", spec.name());
                }
            }
            let limits = role.limits();
            assert!(limits.max_tokens <= MAX_TOKENS);
            assert!(limits.max_tool_calls <= MAX_TOOL_CALLS);
            assert!(limits.max_wall_secs <= MAX_WALL_SECS);
        }
        Ok(())
    }

    #[test]
    fn test_parse_call_accepts_only_the_offered_strict_calls() -> TestResult {
        let create = SetupHelpRole::load(SetupHelpSituation::NoDefinition)?;
        let select = SetupHelpRole::load(SetupHelpSituation::SeveralDefinitions)?;
        for arguments in [json!(null), json!({})] {
            assert_eq!(
                create.parse_call(&call(SETUP_STATUS, arguments)),
                Ok(SetupHelpCall::Status)
            );
        }
        assert_eq!(
            create.parse_call(&call(
                SETUP_PROPOSE_UIA,
                json!({"name": "Ada", "identity": null, "personality": "ruhig"}),
            )),
            Ok(SetupHelpCall::ProposeUia(UiaProposal {
                name: "Ada".to_owned(),
                identity: None,
                personality: Some("ruhig".to_owned()),
            }))
        );
        assert_eq!(
            select.parse_call(&call(
                SETUP_PROPOSE_SELECTION,
                json!({"definition_id": "harwness.agent.ada@1"}),
            )),
            Ok(SetupHelpCall::ProposeSelection(
                "harwness.agent.ada@1".to_owned()
            ))
        );

        let foreign = json!({"path": "secret-marker"});
        for (role, name, arguments) in [
            (&create, "fs.write", foreign.clone()),
            (&create, SETUP_STATUS, foreign.clone()),
            (
                &create,
                SETUP_PROPOSE_SELECTION,
                json!({"definition_id": "harwness.agent.ada@1"}),
            ),
            (&select, SETUP_PROPOSE_UIA, json!({"name": "Ada"})),
            (
                &create,
                SETUP_PROPOSE_UIA,
                json!({"name": "Ada", "path": "secret-marker"}),
            ),
            (&select, SETUP_PROPOSE_SELECTION, foreign.clone()),
        ] {
            let result = role.parse_call(&call(name, arguments));
            assert!(
                result.is_err_and(|message| !message.contains("secret-marker")),
                "{name}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_setup_help_stays_unknown_to_normal_sessions() {
        assert!(SETUP_HELP_PROMPT.len() <= 2000);
        for tool in SETUP_HELP_TOOLS {
            assert!(tool_permission(tool).is_none(), "{tool}");
        }
        assert!(profile_for_role(SETUP_HELP_NAME).is_none());
    }
}
