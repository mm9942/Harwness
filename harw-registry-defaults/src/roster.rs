//! Der Agenten-Roster: alle startbaren Agenten eines Laufs — eingebaute
//! Rollen plus benutzerdefinierte Agenten aus Profil und vertrautem Projekt
//! (Plan R9, Teil B).
//!
//! # Warum
//! Bis Plan R9 war nur [`role_names::ALL`] startbar. Eine Definition unter
//! `~/.harw/profiles/<p>/agents/<name>/definition.toml` oder
//! `<projekt>/.harw/agents/<name>/definition.toml` wurde zwar entdeckt und
//! gesenkt (`config_agents::ConfigAgents::executable_agents`), war aber nie
//! ein Spawn-Ziel.
//!
//! # Regeln für benutzerdefinierte Agenten
//! Jede gesenkte Definition mit Rolle `worker`, `uia-worker`,
//! `child-orchestrator` oder `root-orchestrator` wird ein Spawn-Ziel unter
//! ihrer `specialization`; `user-interface` und `agent-steward` nie:
//!
//! - **Namenskollision:** trägt sie den Namen einer eingebauten Rolle oder
//!   Basis, gewinnt die eingebaute; die Definition wird mit Warnung
//!   übersprungen. Zwei benutzerdefinierte Agenten mit derselben
//!   Spezialisierung: der mit der kleineren `DefinitionId` gewinnt, der
//!   andere wird gemeldet.
//! - **Basisrolle:** die nächste eingebaute Rolle in ihrer `extends`-Kette
//!   (aus dem Auflösungs-Trace der IR). Erweitert sie nur eine Basis, gilt
//!   für Worker der generische read-only Worker [`GENERIC_WORKER_BASE`]
//!   (Spawn-Tiefe höchstens 1), für Child-Orchestratoren die Basis
//!   `child-orchestrator-base` mit der Planungsoberfläche von
//!   [`GENERIC_CHILD_ORCHESTRATOR_BASE`], für UIA-Worker
//!   [`GENERIC_UIA_WORKER_BASE`], für Root-Orchestratoren
//!   [`GENERIC_ROOT_ORCHESTRATOR_BASE`] (auch über einer
//!   Child-Orchestrator-Rolle). Sonst muss die Organisationsrolle der Basis
//!   der eigenen gleichen; tut sie es nicht, wird die Definition
//!   übersprungen.
//! - **Generischer Schreib-Worker:** admittiert ein Worker, der nur
//!   `worker-base` erweitert, `fs.write`/`fs.edit`, gilt statt der
//!   Analyst-Decke die eines schreibenden Workers
//!   ([`GENERIC_WRITING_WORKER_PROFILE`] = `WorkspaceEdit`, dazu
//!   [`GENERIC_WORKER_WRITE_TOOLS`]) — Nutzerentscheidung Plan R9 für
//!   Schreib-Worker wie `synthesis-writer`. `shell.*` und `web.*` bleiben
//!   draußen; jeder Schreibzugriff läuft wie bei jeder anderen Rolle durch
//!   Sandbox und Freigabekette des Kindes.
//! - **Querschnittswerkzeuge:** [`ALWAYS_AVAILABLE_TOOLS`] (`skills.*`,
//!   `agents.catalog`/`agents.delegate`) werden nicht vom Schnitt entfernt:
//!   admittiert die Basisrolle sie, bekommt der Agent sie auch ohne eigene
//!   Aufzählung — außer er verbietet sie ausdrücklich.
//! - **Rechtedecke:** Reducer und Composition-Werkzeuge sind die der
//!   Basisrolle ([`AgentRoster::base_role`]). Die typisierte IR wird unter
//!   die der Basis geklemmt ([`AgentIr::clamped_to`]): Werkzeuge nur im
//!   Schnitt, Budget und `max_depth` höchstens die der Basis. Eine
//!   Definition kann ihre Rechte damit nur verengen, nie erweitern. Rechte
//!   über der Basis gibt es weiterhin nur über den Steward und
//!   `user_required`.
//! - **Aus der IR (#22 Welle 1B):** Instruktionen, Beschreibung,
//!   Delegationsziele (`[delegation].targets`, sonst die der Basisrolle) und
//!   das Rechte-Manifest kommen aus der geklemmten [`AgentIr`]
//!   ([`RosterEntry::ir`]); das Registry-Profil eines eigenen Agenten folgt
//!   aus Manifest plus Basisrolle ([`custom_registry_profile`]).
//!
//! - **Weitergabe:** `[delegation].pass_on_tools` wird wie die Werkzeuge
//!   unter die Basis geklemmt. Nur über `child-orchestrator-base` gilt dazu
//!   [`GENERIC_CHILD_ORCHESTRATOR_PASS_ON_TOOLS`] als Grenze dessen, was eine
//!   Definition nennen darf.
//! - **Auswahl:** Herkunft, Auftragsarten, Stichwörter und benötigte
//!   Werkzeuge stehen am [`RosterEntry`]. Den generischen Agenten einer
//!   Rollengruppe darf nur die Nutzerin selbst ersetzen
//!   ([`RosterEntry::generic`]).
//! - **Warnungen:** alles, was übersprungen oder weggeklemmt wurde, steht in
//!   [`AgentRoster::warnings`] und wird genau einmal geloggt.
//!
//! # Konsumenten
//! `harw-runtime` registriert [`AgentRoster::names`] im Spawner und reicht
//! [`AgentRoster::definitions`] an die Kind-Fabriken. Welle 2 (Katalog,
//! `agents.delegate`) liest [`AgentRoster::entries`].
//!
//! # Nebenläufigkeit
//! Nach [`AgentRoster::build`] unveränderlich; `Send + Sync`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use harw_agent_dsl::ir_v2::{NetworkMode, Permissions};
use harw_agent_dsl::layers::DefinitionLayer;
use harw_agent_dsl::roles::AgentRoleId;
use harw_agent_dsl::{AgentIr, ExecutableAgentIr};
use harw_authority::{Permission, PermissionSet};
use time::OffsetDateTime;

use crate::config_agents::{AgentDefinitionMeta, AgentOrigin, ConfigAgents};
use crate::embedded_agents::{
    BASE_DEFINITION_NAMES, CHILD_ORCHESTRATOR_BASE_NAME, WORKER_BASE_NAME, builtin_agent_irs,
    builtin_base_irs,
};
use crate::error::RegistryDefaultsError;
use crate::profile::{RegistryProfile, profile_for_role, role_names};

/// Basisrolle eines benutzerdefinierten Workers, der nur `worker-base`
/// erweitert: read-only Workspace-Zugriff ohne Netz (`ReadOnlyExplore`, Web
/// ausdrücklich verboten).
pub const GENERIC_WORKER_BASE: &str = role_names::ANALYST;

/// Spawn-Tiefe, die ein generischer benutzerdefinierter Worker höchstens
/// bekommt (die generische Basis [`GENERIC_WORKER_BASE`] darf zwei).
pub const GENERIC_WORKER_MAX_DEPTH: u32 = 1;

/// Basisrolle (Profil, Reducer, Delegationsziele) eines benutzerdefinierten
/// Child-Orchestrators, der nur `child-orchestrator-base` erweitert:
/// `Planning` ohne Netz-Durchreichung.
pub const GENERIC_CHILD_ORCHESTRATOR_BASE: &str = role_names::ANALYSIS_ORCHESTRATOR;

/// Basisrolle eines benutzerdefinierten Root-Orchestrators ohne eingebaute
/// Root-Rolle in seiner Kette.
pub const GENERIC_ROOT_ORCHESTRATOR_BASE: &str = role_names::ROOT_ORCHESTRATOR;

/// Basisrolle eines benutzerdefinierten UIA-Workers ohne eingebaute
/// UIA-Worker-Rolle in seiner Kette: die read-only Erkundung der UIA.
pub const GENERIC_UIA_WORKER_BASE: &str = role_names::UIA_EXPLORER;

/// Die Schreibwerkzeuge, die ein generischer Worker (nur `worker-base`)
/// über der Decke von [`GENERIC_WORKER_BASE`] behalten darf, wenn seine
/// Definition sie admittiert (Nutzerentscheidung Plan R9: ein
/// benutzerdefinierter Schreib-Worker wie `synthesis-writer` schreibt in
/// seinen Auftrag). Keine Shell, kein Netz.
pub const GENERIC_WORKER_WRITE_TOOLS: &[&str] = &["fs.write", "fs.edit"];

/// Die Werkzeuge, die eine Definition über `child-orchestrator-base` in
/// `[delegation].pass_on_tools` nennen darf.
///
/// # Description
/// Eine Grenze, keine Gewährung: nichts davon wird dem Orchestrator selbst
/// zugänglich, und nichts gelangt in seine Weitergabe, das seine Definition
/// nicht ausdrücklich nennt. Über einer eingebauten Rolle gilt stattdessen
/// allein deren eigene Liste. Ein Test vergleicht die Namen mit den
/// Werkzeugfamilien in [`crate::profile`].
///
/// `shell.exec` und die Job-Werkzeuge stehen seit der Entscheidung vom
/// 22.12.2026 darin: ein Orchestrator lässt Befehle durch seine Worker
/// ausführen und führt sie nie selbst aus. Die Freigaberegeln der Werkzeuge
/// gelten beim Worker unverändert.
pub const GENERIC_CHILD_ORCHESTRATOR_PASS_ON_TOOLS: &[&str] = &[
    "fs.write",
    "fs.edit",
    "web.fetch",
    "web.search",
    "web.docs_rs",
    "web.crates_io",
    "fsread.ls",
    "fsread.stat",
    "fsread.find",
    "fsread.du",
    "fsread.df",
    "fsread.wc",
    "fsread.head",
    "fsread.tail",
    "fsread.cat",
    "fsread.file",
    "fsread.tree",
    "fsread.readlink",
    "fsread.realpath",
    "fsread.hash",
    "fsread.diff",
    "fsread.json",
    "git.status",
    "git.diff",
    "git.log",
    "git.show",
    "git.branch",
    "git.blame",
    "cargo.test_one",
    "shell.exec",
    "job.start",
    "job.status",
    "job.logs",
    "job.stop",
    "job.list",
    "job.suspend",
    "job.resume",
];

/// Definitions-Id des mitgelieferten `test-engineer` (`harw-home`-Bundle).
pub const TEST_ENGINEER_DEFINITION_ID: &str = "harwness.agent.test-engineer@1";

/// Werkzeuge, die zusätzlich zu [`GENERIC_WORKER_WRITE_TOOLS`] **nur** der
/// `test-engineer` über der generischen Worker-Decke behält: `cargo.test_one`
/// (genau ein Test hinter dem Rebuild-Wächter; weder `shell.exec` noch andere
/// `cargo.*`). Kein anderer generischer Worker bekommt es, auch wenn seine
/// Definition es admittiert — die Klemme entfernt es dort.
pub const TEST_ENGINEER_EXTRA_TOOLS: &[&str] = crate::profile::CARGO_TEST_ONE_TOOLS;

/// Das Registry-Profil eines generischen schreibenden Workers:
/// Workspace lesen und schreiben, ohne `shell.*` und ohne `web.*`.
pub const GENERIC_WRITING_WORKER_PROFILE: RegistryProfile = RegistryProfile::WorkspaceEdit;

/// Querschnittliche Katalogwerkzeuge, die jeder benutzerdefinierte Agent
/// erhält, sobald seine Basisrolle sie admittiert — auch wenn seine eigene
/// Definition sie nicht aufzählt, und nie, wenn sie sie ausdrücklich
/// verbietet. Rein lesend bzw. an Sichtbarkeit und Organisationsrolle
/// gebunden; sie erweitern keine Rechte über die Basis hinaus.
pub const ALWAYS_AVAILABLE_TOOLS: &[&str] = &[
    "skills.search",
    "skills.load",
    "agents.catalog",
    "agents.delegate",
];

/// Was die Laufzeit für einen benutzerdefinierten Agenten zusätzlich zur
/// geklemmten IR braucht ([`AgentRoster::custom_wiring`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomAgentWiring {
    /// Die eingebaute Rolle, deren namensgebundene Tabellen gelten
    /// (Composition-Werkzeuge, Reducer, Delegationsziele, interne
    /// Modellstelle).
    pub base_role: String,
    /// Das Registry-Profil, mit dem die Kind-Registry montiert wird
    /// ([`custom_registry_profile`]).
    pub profile: RegistryProfile,
    /// Instruktionstext der IR (`instructions_file` bzw. `system.md`), falls
    /// nicht leer.
    pub instructions: Option<String>,
    /// `[delegation].targets` der IR: die eigenen oder die beim Klemmen von
    /// der Basisrolle übernommenen
    /// ([`crate::authority::delegation_targets_for_role`]). `None` nur, wenn
    /// auch die Basisrolle keine Liste trägt; eine leere Liste heißt: keine
    /// Ziele.
    pub delegation_targets: Option<Vec<String>>,
    /// Die geklemmte, typisierte IR des Agenten (#22 Welle 1B).
    pub ir: Arc<AgentIr>,
}

/// Woher ein Roster-Eintrag stammt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RosterSource {
    /// Eine eingebaute Rolle aus [`role_names::ALL`].
    BuiltIn,
    /// Eine benutzerdefinierte Definition aus Profil oder vertrautem Projekt.
    Custom {
        /// Die kanonische `DefinitionId` (`ConfigAgents::agent_irs`).
        definition_id: String,
        /// Die höchste Schicht, aus der die Definition stammt.
        layer: Option<DefinitionLayer>,
    },
}

/// Ein startbarer Agent, wie ihn Katalog und Delegation sehen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterEntry {
    /// Der Spawn-Name (Rollenname bzw. `specialization`).
    pub name: String,
    /// Die Organisationsrolle aus der IR.
    pub role: AgentRoleId,
    /// Menschenlesbare Beschreibung aus der IR, falls vorhanden.
    pub description: Option<String>,
    /// Die fest gebundenen Skills der Definition.
    pub skills: Vec<String>,
    /// Die eingebaute Rolle, deren Reducer und Composition-Werkzeuge
    /// gelten. Für eingebaute Rollen der eigene Name.
    pub base_role: String,
    /// Das Registry-Profil: für eingebaute Rollen das ihrer Rollentabelle,
    /// für benutzerdefinierte aus Rechte-Manifest und Basisrolle
    /// ([`custom_registry_profile`]).
    pub profile: RegistryProfile,
    /// Die effektiv admittierten Werkzeuge (geklemmte IR).
    pub tools: Vec<String>,
    /// `true`, wenn kein admittiertes Werkzeug schreibt oder Prozesse startet.
    pub read_only: bool,
    /// Spawn-Tiefe unterhalb dieses Agenten (geklemmt).
    pub max_depth: Option<u32>,
    /// Token-Budget (geklemmt), falls die Definition eines trägt.
    pub budget_tokens: Option<u64>,
    /// Eingebaut oder benutzerdefiniert, samt `DefinitionId`.
    pub source: RosterSource,
    /// Wem die Definition gehört; Grundlage der Vertrauensregeln.
    pub origin: AgentOrigin,
    /// Auftragsarten aus `[selection].task_kinds`.
    pub task_kinds: Vec<String>,
    /// Stichwörter aus `[selection].keywords`.
    pub keywords: Vec<String>,
    /// `true` für den Agenten, der Aufträge seiner Rollengruppe ohne
    /// passende Spezialisierung annimmt. Nur dieses Feld ist maßgeblich:
    /// `ir.selection.generic` bleibt auch dort stehen, wo der Roster den
    /// Anspruch abgelehnt hat.
    pub generic: bool,
    /// Werkzeuge, ohne die ein Start sinnlos ist: die eigenen
    /// `[selection].requires`, sonst die der Basisrolle, soweit die geklemmte
    /// IR sie admittiert. Ein weggeklemmtes eigenes Pflichtwerkzeug bleibt
    /// hier als fehlend sichtbar.
    pub required_tools: Vec<String>,
    /// Die Rechte, die [`Self::required_tools`] verlangen.
    pub required_permissions: PermissionSet,
    /// Die (für benutzerdefinierte Agenten geklemmte) typisierte IR — Quelle
    /// von Instruktionen, Delegationszielen und Rechte-Manifest (#22 Welle 1B).
    pub ir: Arc<AgentIr>,
}

impl RosterEntry {
    /// Eine einzeilige Zusammenfassung der Rechte aus dem Rechte-Manifest der
    /// IR, z. B. `"read-only exploration agent; read-only; 18 tools"` (mit
    /// `"; network"`, wenn das Manifest Netzwerkzeuge admittiert).
    #[must_use]
    pub fn profile_summary(&self) -> String {
        format!(
            "{}; {}; {} tools{}",
            self.profile.role_description(),
            if self.read_only {
                "read-only"
            } else {
                "writes/executes"
            },
            self.tools.len(),
            if self.ir.permissions.network.mode == NetworkMode::Off {
                ""
            } else {
                "; network"
            }
        )
    }

    /// `true` für einen benutzerdefinierten Agenten.
    #[must_use]
    pub fn is_custom(&self) -> bool {
        matches!(self.source, RosterSource::Custom { .. })
    }

    /// Der nicht leere Instruktionstext der IR.
    #[must_use]
    pub fn instructions(&self) -> Option<&str> {
        let text = self.ir.instructions.text.as_str();
        (!text.trim().is_empty()).then_some(text)
    }
}

/// Warum eine eigene Definition kein Spawn-Ziel wurde.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RosterSkipReason {
    /// Diese Organisationsrolle startet der Roster nie.
    RoleNotStartable(AgentRoleId),
    /// Die `DefinitionId` gehört einer eingebauten Definition.
    BuiltInId,
    /// Der Name gehört einer eingebauten Rolle oder Basis.
    BuiltInName,
    /// Eine Definition mit kleinerer `DefinitionId` trägt den Namen schon.
    DuplicateName,
    /// Keine Basis passt zur Organisationsrolle.
    NoMatchingBaseRole,
    /// Die Basisrolle hat kein Registry-Profil.
    BaseRoleWithoutProfile,
    /// This in-process roster cannot provide launch-time isolation.
    LaunchContractUnavailable,
}

/// Was der Roster an eigenen Definitionen übersprungen, weggeklemmt oder
/// abgelehnt hat ([`AgentRoster::warnings`]). Trägt nur Namen, nie
/// Instruktionstext.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RosterWarning {
    /// Die Definition ist nicht startbar.
    Skipped {
        /// Ihre `DefinitionId`.
        definition_id: String,
        /// Ihr Name (`specialization`).
        agent: String,
        /// Der Grund.
        reason: RosterSkipReason,
    },
    /// Admittierte Werkzeuge liegen über der Decke und entfallen.
    ToolsRemoved {
        /// Der Agent.
        agent: String,
        /// Die entfernten Werkzeuge.
        tools: Vec<String>,
    },
    /// Weitergabe-Werkzeuge liegen über der Decke und entfallen.
    PassOnToolsRemoved {
        /// Der Agent.
        agent: String,
        /// Die entfernten Werkzeuge.
        tools: Vec<String>,
    },
    /// Freigegebene Child-Orchestratoren liegen über der Decke und entfallen.
    ChildOrchestratorsRemoved {
        /// Der Agent.
        agent: String,
        /// Die entfernten Namen.
        names: Vec<String>,
    },
    /// Die Definition hat keinen `[selection]`-Abschnitt und wird deshalb nur
    /// über ihren Namen gefunden.
    NoSelection {
        /// Der Agent.
        agent: String,
    },
    /// Ein Delegationsziel braucht Werkzeuge, die der Agent weder selbst hat
    /// noch weitergeben darf.
    TargetToolsMissing {
        /// Der delegierende Agent.
        agent: String,
        /// Das Ziel.
        target: String,
        /// Die fehlenden Pflichtwerkzeuge.
        tools: Vec<String>,
    },
    /// `generic = true` gilt nur für Definitionen der Nutzerin selbst.
    GenericRefused {
        /// Der Agent.
        agent: String,
        /// Seine Herkunft.
        origin: AgentOrigin,
    },
    /// Mehrere eigene Definitionen einer Rollengruppe wollen generisch sein;
    /// keine wird es.
    SeveralGeneric {
        /// Die Agenten, sortiert.
        agents: Vec<String>,
    },
}

impl RosterWarning {
    /// Meldet die Warnung im Protokoll: `warn`, für unveränderte
    /// Bundle-Definitionen nur `debug`, weil die Nutzerin sie nicht beheben
    /// kann.
    fn log(&self, origin: AgentOrigin) {
        if origin == AgentOrigin::Bundled {
            tracing::debug!(warning = ?self, "registry.roster.warning");
        } else {
            tracing::warn!(warning = ?self, "registry.roster.warning");
        }
    }
}

/// Der Roster aller startbaren Agenten eines Laufs.
#[derive(Debug, Clone, Default)]
pub struct AgentRoster {
    /// Einträge nach Spawn-Name.
    entries: BTreeMap<String, RosterEntry>,
    /// Die Laufzeitsicht der (für benutzerdefinierte Agenten geklemmten) IRs
    /// nach Spawn-Name, `ExecutableAgentIr::from(&entry.ir)`.
    definitions: HashMap<String, ExecutableAgentIr>,
    /// Instruktionstexte benutzerdefinierter Agenten nach Spawn-Name (aus
    /// der IR, für [`Self::all_instructions`]).
    instructions: HashMap<String, String>,
    /// Übersprungenes und Weggeklemmtes, in Prüfreihenfolge.
    warnings: Vec<RosterWarning>,
}

/// Welche Basis ein benutzerdefinierter Agent in seiner Kette trägt.
enum Ancestor<'a> {
    /// Eine eingebaute, startbare Rolle.
    Role(&'a str),
    /// Einer der Basis-Layer ([`BASE_DEFINITION_NAMES`]).
    Base(&'a str),
}

impl AgentRoster {
    /// Baut den Roster aus den eingebauten Rollen und den gesenkten
    /// Definitionen der Config ([`ConfigAgents`]; Kompatibilitätsweg für
    /// Aufrufer mit der Laufzeitsicht).
    ///
    /// # Description
    /// `builtin` bestimmt nur, **welche** eingebauten Rollen aufgenommen
    /// werden; ihre typisierte IR wird über
    /// [`crate::embedded_agents::builtin_agent_irs`] gesenkt (die Sicht ist
    /// golden-geprüft gleich). Wer die IRs schon hat, nimmt
    /// [`Self::from_irs`].
    ///
    /// # Errors
    /// Wie [`Self::build`], dazu das Senken der eingebauten Rollen.
    pub fn from_config(
        builtin: &HashMap<String, ExecutableAgentIr>,
        agents: &ConfigAgents,
    ) -> Result<Self, RegistryDefaultsError> {
        let irs: HashMap<String, AgentIr> = builtin_agent_irs(OffsetDateTime::now_utc())?
            .into_iter()
            .filter(|(name, _)| builtin.contains_key(name))
            .collect();
        Self::from_irs(&irs, agents)
    }

    /// Baut den Roster aus den typisierten eingebauten Rollen
    /// ([`crate::embedded_agents::builtin_agent_irs`]) und den gesenkten
    /// Definitionen der Config ([`ConfigAgents::agent_irs`], #22 Welle 1B).
    ///
    /// # Errors
    /// Wie [`Self::build`].
    pub fn from_irs(
        builtin: &HashMap<String, AgentIr>,
        agents: &ConfigAgents,
    ) -> Result<Self, RegistryDefaultsError> {
        Self::build(builtin, &agents.agent_irs, &agents.agent_definition_meta)
    }

    /// Baut den Roster.
    ///
    /// # Description
    /// Eingebaute Rollen kommen unverändert hinein. Eigene Definitionen
    /// werden nach `DefinitionId` sortiert geprüft: startbare
    /// Organisationsrolle, freie ID und freier Name, passende Decke. Vor dem
    /// Klemmen übernimmt die IR die Delegationsziele ihrer Basisrolle, falls
    /// sie keine nennt; eine genannte leere Liste bleibt leer. Danach prüft
    /// der Roster über alle Einträge hinweg, wer generisch ist und welchen
    /// Zielen Pflichtwerkzeuge fehlen. Alles Übersprungene und Weggeklemmte
    /// steht in [`Self::warnings`].
    ///
    /// # Arguments
    /// - `builtin`: die typisierten eingebauten Rollen
    ///   ([`crate::embedded_agents::builtin_agent_irs`]), nach Rollenname.
    /// - `local`: die typisierten Definitionen der vertrauten Layer
    ///   ([`ConfigAgents::agent_irs`]), nach `DefinitionId`.
    /// - `meta`: Schicht und Herkunft dazu
    ///   ([`ConfigAgents::agent_definition_meta`]), nach `DefinitionId`. Ohne
    ///   Eintrag gilt [`AgentOrigin::Run`]. Beschreibung, Instruktionen und
    ///   Delegationsziele liest der Roster aus der IR.
    ///
    /// # Errors
    /// [`RegistryDefaultsError`], wenn eine eingebaute Basis nicht senkt
    /// (Defekt der eingebetteten Dateien). Eine ungeeignete
    /// benutzerdefinierte Definition ist nie ein Fehler, sondern wird mit
    /// Warnung übersprungen.
    pub fn build(
        builtin: &HashMap<String, AgentIr>,
        local: &HashMap<String, AgentIr>,
        meta: &HashMap<String, AgentDefinitionMeta>,
    ) -> Result<Self, RegistryDefaultsError> {
        let mut roster = Self::default();
        for (name, ir) in builtin {
            if ir.launch_contract.is_some_and(|contract| contract.needs_enforced_launch()) {
                return Err(RegistryDefaultsError::AgentDefinition {
                    name: name.clone(),
                    source: Box::new(harw_agent_dsl::error::DslError::Parse(
                        "in-process roster cannot enforce launch confinement".into(),
                    )),
                });
            }
            let Some(profile) = profile_for_role(name) else {
                tracing::warn!(role = %name, "registry.roster.builtin_role_without_profile");
                continue;
            };
            roster.insert(
                entry_for(
                    name,
                    Arc::new(ir.clone()),
                    name,
                    profile,
                    RosterSource::BuiltIn,
                    AgentOrigin::BuiltIn,
                    own_required_tools(ir).to_vec(),
                ),
                false,
            );
        }
        if local.is_empty() {
            return Ok(roster);
        }

        let bases = builtin_base_irs(OffsetDateTime::now_utc())?;
        let builtin_by_id: HashMap<String, &str> = builtin
            .iter()
            .map(|(name, ir)| (ir.id.to_string(), name.as_str()))
            .collect();
        let base_by_id: HashMap<String, &str> = bases
            .iter()
            .map(|(name, ir)| (ir.id.to_string(), name.as_str()))
            .collect();

        let mut warnings: Vec<(RosterWarning, AgentOrigin)> = Vec::new();
        let mut sorted: Vec<(&String, &AgentIr)> = local.iter().collect();
        sorted.sort_by_key(|(id, _)| *id);
        for (id, ir) in sorted {
            let name = ir.specialization.clone();
            let origin = meta.get(id).map(|meta| meta.origin).unwrap_or_default();
            let skipped = |reason: RosterSkipReason| {
                (
                    RosterWarning::Skipped {
                        definition_id: id.clone(),
                        agent: name.clone(),
                        reason,
                    },
                    origin,
                )
            };
            if !matches!(
                ir.role,
                AgentRoleId::Worker
                    | AgentRoleId::UiaWorker
                    | AgentRoleId::ChildOrchestrator
                    | AgentRoleId::RootOrchestrator
            ) {
                warnings.push(skipped(RosterSkipReason::RoleNotStartable(ir.role)));
                continue;
            }
            if ir.launch_contract.is_some_and(|contract| contract.needs_enforced_launch()) {
                warnings.push(skipped(RosterSkipReason::LaunchContractUnavailable));
                continue;
            }
            if builtin_by_id.contains_key(id) || base_by_id.contains_key(id) {
                warnings.push(skipped(RosterSkipReason::BuiltInId));
                continue;
            }
            if builtin.contains_key(&name) || BASE_DEFINITION_NAMES.contains(&name.as_str()) {
                warnings.push(skipped(RosterSkipReason::BuiltInName));
                continue;
            }
            if roster.entries.contains_key(&name) {
                warnings.push(skipped(RosterSkipReason::DuplicateName));
                continue;
            }
            let Some(Ceiling {
                base_role,
                ir: ceiling,
                depth_cap,
                writes,
                pass_on,
            }) = ceiling_for(ir, &builtin_by_id, &base_by_id, builtin, &bases)
            else {
                warnings.push(skipped(RosterSkipReason::NoMatchingBaseRole));
                continue;
            };
            let mut extra_allowed: Vec<&str> = if writes {
                GENERIC_WORKER_WRITE_TOOLS.to_vec()
            } else {
                Vec::new()
            };
            if writes && id.as_str() == TEST_ENGINEER_DEFINITION_ID {
                extra_allowed.extend_from_slice(TEST_ENGINEER_EXTRA_TOOLS);
            }
            // A custom orchestrator with a `[work_driver]` section gets
            // `work_driver.enqueue/status/stop` from lowering; without this
            // they would be dropped again here because the base ceiling
            // (a plain orchestrator role) does not carry them. Only widen
            // the clamp for these three names, and only when the IR
            // actually carries a `[work_driver]` section.
            if ir.work_driver.is_some() {
                extra_allowed.extend_from_slice(crate::capability_catalog::WORK_DRIVER_TOOLS);
            }
            // Geerbte Ziele gehören vor die Klemme in die IR: nur so stehen
            // sie in Manifest und Snapshot, und jede Sicht zeigt dieselben.
            // `Some([])` ist eine Aussage (keine Ziele) und bleibt.
            let mut unclamped = ir.clone();
            if unclamped.spawn.delegation_targets.is_none() {
                unclamped.spawn.delegation_targets =
                    crate::authority::delegation_targets_for_role(base_role);
            }
            let mut clamped = unclamped.clamped_to_with_pass_on(ceiling, &extra_allowed, pass_on);
            if let Some(cap) = depth_cap {
                clamped = clamped.with_max_depth_at_most(cap);
            }
            let always: Vec<&str> = ALWAYS_AVAILABLE_TOOLS
                .iter()
                .copied()
                .filter(|tool| {
                    ceiling
                        .tools
                        .admitted
                        .iter()
                        .any(|admitted| admitted == tool)
                })
                .collect();
            if !always.is_empty() {
                clamped = clamped.with_additional_admitted(&always);
            }
            // Plan R9, Teil F: `job.*` gehört zu `shell.exec` — ein eigener
            // Agent über einer Shell-Rolle behält es, auch wenn seine
            // Definition nur `shell.exec` aufzählt; über einer
            // Orchestrator-Basis die Kontrollwerkzeuge. Nie über die Decke
            // der Basis hinaus, nie gegen ein ausdrückliches `forbidden`.
            let jobs = job_companion_tools(&clamped, ceiling);
            if !jobs.is_empty() {
                clamped = clamped.with_additional_admitted(&jobs);
            }
            // #22 Welle 1B: das Profil folgt dem Rechte-Manifest der
            // geklemmten IR plus der Basisrolle, nie weiter als die Basis.
            let Some(profile) = custom_registry_profile(base_role, &clamped.permissions, writes)
            else {
                warnings.push(skipped(RosterSkipReason::BaseRoleWithoutProfile));
                continue;
            };
            warnings.extend(
                clamp_warnings(&name, ir, &clamped)
                    .into_iter()
                    .map(|warning| (warning, origin)),
            );
            let required_tools = required_tools_for(&clamped, builtin.get(base_role));
            let entry = entry_for(
                &name,
                Arc::new(clamped),
                base_role,
                profile,
                RosterSource::Custom {
                    definition_id: id.clone(),
                    layer: meta.get(id).and_then(|meta| meta.layer),
                },
                origin,
                required_tools,
            );
            tracing::debug!(
                agent = %name,
                base = %base_role,
                definition = %id,
                profile = ?profile,
                "registry.roster.custom_agent_registered"
            );
            roster.insert(entry, true);
        }
        warnings.extend(roster.resolve_generic());
        warnings.extend(roster.target_warnings());
        for (warning, origin) in &warnings {
            warning.log(*origin);
        }
        roster.warnings = warnings.into_iter().map(|(warning, _)| warning).collect();
        Ok(roster)
    }

    /// Entscheidet je Rollengruppe, wer generisch ist
    /// ([`RosterEntry::generic`]).
    ///
    /// # Description
    /// Genau eine Definition der Nutzerin ersetzt die eingebaute Rolle ihrer
    /// Gruppe. Bei mehreren gewinnt keine; Definitionen anderer Herkunft
    /// werden nie generisch, denn sie könnten sonst allgemeine Aufträge an
    /// sich ziehen.
    fn resolve_generic(&mut self) -> Vec<(RosterWarning, AgentOrigin)> {
        let mut warnings = Vec::new();
        for group in [
            GenericGroup::Orchestrators,
            GenericGroup::UiaWorkers,
            GenericGroup::Workers,
        ] {
            let mut owned: Vec<String> = Vec::new();
            for entry in self.entries.values_mut().filter(|entry| {
                entry.is_custom() && entry.generic && GenericGroup::of(entry.role) == Some(group)
            }) {
                entry.generic = false;
                if entry.origin == AgentOrigin::Owner {
                    owned.push(entry.name.clone());
                } else {
                    warnings.push((
                        RosterWarning::GenericRefused {
                            agent: entry.name.clone(),
                            origin: entry.origin,
                        },
                        entry.origin,
                    ));
                }
            }
            if owned.len() > 1 {
                warnings.push((
                    RosterWarning::SeveralGeneric { agents: owned },
                    AgentOrigin::Owner,
                ));
                continue;
            }
            let Some(chosen) = owned.pop() else {
                continue;
            };
            for entry in self
                .entries
                .values_mut()
                .filter(|entry| GenericGroup::of(entry.role) == Some(group))
            {
                entry.generic = entry.name == chosen;
            }
        }
        warnings
    }

    /// Prüft die Delegationsziele der eigenen Agenten: jedes Pflichtwerkzeug
    /// eines Ziels muss der Agent selbst haben oder weitergeben dürfen. Namen
    /// außerhalb des Rosters bleiben unbeachtet.
    fn target_warnings(&self) -> Vec<(RosterWarning, AgentOrigin)> {
        let mut warnings = Vec::new();
        for entry in self.entries.values().filter(|entry| entry.is_custom()) {
            for name in entry.ir.spawn.delegation_targets.iter().flatten() {
                let Some(target) = self.entries.get(name) else {
                    continue;
                };
                let tools: Vec<String> = target
                    .required_tools
                    .iter()
                    .filter(|tool| {
                        !entry.tools.contains(tool) && !entry.ir.spawn.pass_on_tools.contains(tool)
                    })
                    .cloned()
                    .collect();
                if !tools.is_empty() {
                    warnings.push((
                        RosterWarning::TargetToolsMissing {
                            agent: entry.name.clone(),
                            target: name.clone(),
                            tools,
                        },
                        entry.origin,
                    ));
                }
            }
        }
        warnings
    }

    /// Alles, was der Roster an eigenen Definitionen übersprungen,
    /// weggeklemmt oder abgelehnt hat. Eingebaute Rollen erzeugen keine
    /// Warnung.
    #[must_use]
    pub fn warnings(&self) -> &[RosterWarning] {
        &self.warnings
    }

    /// Nimmt einen Eintrag samt Laufzeitsicht (und bei eigenen Agenten
    /// Instruktionen) auf.
    fn insert(&mut self, entry: RosterEntry, custom: bool) {
        if custom && let Some(text) = entry.instructions() {
            self.instructions
                .insert(entry.name.clone(), text.to_owned());
        }
        self.definitions.insert(
            entry.name.clone(),
            ExecutableAgentIr::from(entry.ir.as_ref()),
        );
        self.entries.insert(entry.name.clone(), entry);
    }

    /// Alle Einträge, nach Spawn-Name sortiert.
    pub fn entries(&self) -> impl Iterator<Item = &RosterEntry> {
        self.entries.values()
    }

    /// Der Eintrag eines Spawn-Namens.
    #[must_use]
    pub fn entry(&self, name: &str) -> Option<&RosterEntry> {
        self.entries.get(name)
    }

    /// Alle Spawn-Namen, sortiert.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    /// Anzahl der Einträge.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// `true` ohne Einträge.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Die Laufzeitsicht aller Einträge nach Spawn-Name — eingebaute
    /// unverändert, benutzerdefinierte geklemmt. Die Kind-Fabriken lesen
    /// daraus Aktivierung, Budget, Skills und Organisationsrolle.
    #[must_use]
    pub fn definitions(&self) -> &HashMap<String, ExecutableAgentIr> {
        &self.definitions
    }

    /// Die typisierte IR eines Eintrags (#22 Welle 1B).
    #[must_use]
    pub fn ir(&self, name: &str) -> Option<&Arc<AgentIr>> {
        self.entries.get(name).map(|entry| &entry.ir)
    }

    /// Die typisierten IRs aller Einträge nach Spawn-Name.
    #[must_use]
    pub fn irs(&self) -> HashMap<String, Arc<AgentIr>> {
        self.entries
            .iter()
            .map(|(name, entry)| (name.clone(), Arc::clone(&entry.ir)))
            .collect()
    }

    /// Die eingebaute Rolle, deren namensgebundene Tabellen (Reducer,
    /// Composition-Werkzeuge, Delegationsziele) für `name` gelten.
    #[must_use]
    pub fn base_role(&self, name: &str) -> Option<&str> {
        self.entries.get(name).map(|entry| entry.base_role.as_str())
    }

    /// Die Zuordnung benutzerdefinierter Spawn-Namen zu ihrer Basisrolle.
    #[must_use]
    pub fn custom_bases(&self) -> HashMap<String, String> {
        self.entries
            .values()
            .filter(|entry| entry.is_custom())
            .map(|entry| (entry.name.clone(), entry.base_role.clone()))
            .collect()
    }

    /// Der Instruktionstext eines benutzerdefinierten Agenten (aus der IR),
    /// falls vorhanden.
    #[must_use]
    pub fn instructions(&self, name: &str) -> Option<&str> {
        self.instructions.get(name).map(String::as_str)
    }

    /// Die Delegationsziele eines Eintrags: die `[delegation].targets` seiner
    /// IR, sonst die seiner Basisrolle bzw. der eingebauten Rolle selbst.
    /// `None` heißt: keine Deklaration.
    #[must_use]
    pub fn delegation_targets(&self, name: &str) -> Option<Vec<String>> {
        let entry = self.entries.get(name)?;
        if let Some(targets) = &entry.ir.spawn.delegation_targets {
            return Some(targets.clone());
        }
        crate::authority::delegation_targets_for_role(&entry.base_role)
    }

    /// Alle Instruktionstexte benutzerdefinierter Agenten nach Spawn-Name.
    #[must_use]
    pub fn all_instructions(&self) -> &HashMap<String, String> {
        &self.instructions
    }

    /// Die Laufzeit-Verdrahtung aller benutzerdefinierten Agenten nach
    /// Spawn-Name (Basisrolle, Profil, Instruktionen, IR).
    #[must_use]
    pub fn custom_wiring(&self) -> HashMap<String, CustomAgentWiring> {
        self.entries
            .values()
            .filter(|entry| entry.is_custom())
            .map(|entry| {
                (
                    entry.name.clone(),
                    CustomAgentWiring {
                        base_role: entry.base_role.clone(),
                        profile: entry.profile,
                        instructions: entry.instructions().map(str::to_owned),
                        delegation_targets: entry.ir.spawn.delegation_targets.clone(),
                        ir: Arc::clone(&entry.ir),
                    },
                )
            })
            .collect()
    }
}

/// Das Registry-Profil eines benutzerdefinierten Agenten aus seinem
/// Rechte-Manifest und seiner Basisrolle (#22 Welle 1B).
///
/// # Description
/// Ausgangspunkt ist das Profil der Basisrolle (bzw. für einen generischen
/// schreibenden Worker [`GENERIC_WRITING_WORKER_PROFILE`]); das Manifest
/// kann es nur **verengen**, nie erweitern:
/// - Nutzt das Manifest kein einziges Werkzeug des Basisprofils und
///   verlangt weder Lesen, Schreiben, Shell, Host noch Netz, gilt
///   [`RegistryProfile::NoTools`] — die Kind-Registry montiert dann keinen
///   Werkzeug-Provider, dessen Rechte der Agent nicht braucht.
/// - Sonst bleibt es beim Basisprofil; die Aktivierung der Sitzung schaltet
///   ohnehin nur die admittierten Werkzeuge frei, und die Rechte der
///   Kind-Registry werden zusätzlich auf das Manifest geschnitten
///   ([`crate::authority::granted_for_ir`]).
///
/// Eingebaute Rollen nutzen weiterhin ausschließlich [`profile_for_role`]
/// (keine Verhaltensänderung); der Test
/// `builtin_manifests_stay_within_their_registry_profiles` hält fest, dass
/// ihr Manifest innerhalb dessen liegt, was ihr Profil gewährt.
///
/// # Returns
/// `None`, wenn die Basisrolle kein Profil hat.
#[must_use]
pub fn custom_registry_profile(
    base_role: &str,
    permissions: &Permissions,
    generic_writer: bool,
) -> Option<RegistryProfile> {
    let base = if generic_writer {
        GENERIC_WRITING_WORKER_PROFILE
    } else {
        profile_for_role(base_role)?
    };
    let base_tools = base.tool_names();
    let uses_profile_tool = permissions
        .tools
        .iter()
        .any(|tool| base_tools.contains(&tool.as_str()));
    let needs_rights = permissions.filesystem.read
        || permissions.filesystem.write
        || permissions.shell
        || permissions.host
        || permissions.network.mode != NetworkMode::Off;
    if !uses_profile_tool && !needs_rights {
        return Some(RegistryProfile::NoTools);
    }
    Some(base)
}

/// Die Rechtedecke eines benutzerdefinierten Agenten.
struct Ceiling<'a> {
    /// Eingebaute Rolle für namensgebundene Tabellen.
    base_role: &'a str,
    /// Die IR, unter die geklemmt wird.
    ir: &'a AgentIr,
    /// Zusätzliche absolute Tiefenobergrenze.
    depth_cap: Option<u32>,
    /// Generischer schreibender Worker ([`GENERIC_WORKER_WRITE_TOOLS`],
    /// [`GENERIC_WRITING_WORKER_PROFILE`]).
    writes: bool,
    /// Werkzeuge, die die Definition über die Decke hinaus zur Weitergabe
    /// nennen darf: [`GENERIC_CHILD_ORCHESTRATOR_PASS_ON_TOOLS`] über
    /// `child-orchestrator-base`, sonst leer.
    pass_on: &'static [&'static str],
}

/// Die Gruppen, in denen es höchstens einen generischen Agenten gibt.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GenericGroup {
    Orchestrators,
    UiaWorkers,
    Workers,
}

impl GenericGroup {
    fn of(role: AgentRoleId) -> Option<Self> {
        match role {
            AgentRoleId::RootOrchestrator | AgentRoleId::ChildOrchestrator => {
                Some(Self::Orchestrators)
            }
            AgentRoleId::UiaWorker => Some(Self::UiaWorkers),
            AgentRoleId::Worker => Some(Self::Workers),
            AgentRoleId::UserInterface | AgentRoleId::AgentSteward => None,
        }
    }
}

/// Die `[selection].requires` einer IR; leer ohne Abschnitt.
fn own_required_tools(ir: &AgentIr) -> &[String] {
    ir.selection
        .as_ref()
        .map(|selection| selection.requires.as_slice())
        .unwrap_or_default()
}

/// Die Pflichtwerkzeuge eines eigenen Agenten
/// ([`RosterEntry::required_tools`]). Eigene bleiben auch dann stehen, wenn
/// die Klemme sie entfernt hat; geerbte zählen nur, wenn der Agent sie hat.
fn required_tools_for(clamped: &AgentIr, base: Option<&AgentIr>) -> Vec<String> {
    let own = own_required_tools(clamped);
    if !own.is_empty() {
        return own.to_vec();
    }
    base.map(own_required_tools)
        .unwrap_or_default()
        .iter()
        .filter(|tool| clamped.tools.admitted.contains(tool))
        .cloned()
        .collect()
}

/// Vergleicht eine Definition mit ihrer fertig geklemmten IR (samt
/// [`ALWAYS_AVAILABLE_TOOLS`] und Job-Werkzeugen). Werkzeuge, die die
/// Definition selbst verbietet, zählen nicht als entfernt.
fn clamp_warnings(name: &str, own: &AgentIr, clamped: &AgentIr) -> Vec<RosterWarning> {
    let removed = |before: &[String], after: &[String]| {
        let mut names: Vec<String> = Vec::new();
        for item in before {
            if !after.contains(item) && !names.contains(item) {
                names.push(item.clone());
            }
        }
        names
    };
    let mut warnings = Vec::new();
    let mut tools = removed(&own.tools.admitted, &clamped.tools.admitted);
    tools.retain(|tool| !own.tools.forbidden.contains(tool));
    if !tools.is_empty() {
        warnings.push(RosterWarning::ToolsRemoved {
            agent: name.to_owned(),
            tools,
        });
    }
    let tools = removed(&own.spawn.pass_on_tools, &clamped.spawn.pass_on_tools);
    if !tools.is_empty() {
        warnings.push(RosterWarning::PassOnToolsRemoved {
            agent: name.to_owned(),
            tools,
        });
    }
    let names = removed(
        &own.spawn.child_orchestrators,
        &clamped.spawn.child_orchestrators,
    );
    if !names.is_empty() {
        warnings.push(RosterWarning::ChildOrchestratorsRemoved {
            agent: name.to_owned(),
            names,
        });
    }
    if own.selection.is_none() {
        warnings.push(RosterWarning::NoSelection {
            agent: name.to_owned(),
        });
    }
    warnings
}

/// Plan R9, Teil F: die `job.*`-Werkzeuge, die ein eigener Agent über seiner
/// Basis zusätzlich behält.
///
/// # Beschreibung
/// `job.start` nur, wenn die (geklemmte) Definition `shell.exec` admittiert;
/// die lesenden/steuernden Werkzeuge (`job.status/logs/stop/list/suspend/resume`)
/// immer. Nur `job.start` hängt an `shell.exec`; `job.suspend` und
/// `job.resume` fragen über `ALWAYS_ASK_TOOLS` nach (PL-100 WP 3.5). In jedem
/// Fall nur, was die Basis selbst admittiert.
fn job_companion_tools<'a>(clamped: &AgentIr, ceiling: &'a AgentIr) -> Vec<&'a str> {
    let admits_shell = clamped
        .tools
        .admitted
        .iter()
        .any(|tool| tool == "shell.exec");
    ceiling
        .tools
        .admitted
        .iter()
        .map(String::as_str)
        .filter(|tool| crate::profile::JOB_TOOLS.contains(tool))
        .filter(|tool| admits_shell || *tool != harw_tool_job::JOB_START_TOOL)
        .collect()
}

/// Bestimmt Basisrolle, Rechtedecke und optionale Tiefenobergrenze eines
/// benutzerdefinierten Agenten. `None`, wenn keine passende Basis existiert.
///
/// Ein eigener Root-Orchestrator läuft unter der eingebauten Root-Rolle seiner
/// Kette. Trägt sie keine oder nur eine Child-Orchestrator-Rolle, gilt
/// [`GENERIC_ROOT_ORCHESTRATOR_BASE`]; über einer Worker-Rolle gibt es keine
/// Decke.
fn ceiling_for<'a>(
    ir: &AgentIr,
    builtin_by_id: &HashMap<String, &'a str>,
    base_by_id: &HashMap<String, &'a str>,
    builtin: &'a HashMap<String, AgentIr>,
    bases: &'a HashMap<String, AgentIr>,
) -> Option<Ceiling<'a>> {
    let ancestor = ir
        .trace
        .steps
        .iter()
        .rev()
        .filter(|step| step.kind == "base")
        .find_map(|step| {
            builtin_by_id
                .get(&step.source)
                .map(|name| Ancestor::Role(name))
                .or_else(|| {
                    base_by_id
                        .get(&step.source)
                        .map(|name| Ancestor::Base(name))
                })
        });
    let role = ir.role;
    match ancestor {
        Some(Ancestor::Role(name)) => {
            let ceiling = builtin.get(name)?;
            if role == AgentRoleId::RootOrchestrator
                && ceiling.role == AgentRoleId::ChildOrchestrator
            {
                return generic_ceiling(ir, builtin, bases);
            }
            (ceiling.role == role).then_some(Ceiling {
                base_role: name,
                ir: ceiling,
                depth_cap: None,
                writes: false,
                pass_on: &[],
            })
        }
        Some(Ancestor::Base(base)) => match (base, role) {
            (CHILD_ORCHESTRATOR_BASE_NAME, AgentRoleId::ChildOrchestrator) => Some(Ceiling {
                base_role: GENERIC_CHILD_ORCHESTRATOR_BASE,
                ir: bases.get(CHILD_ORCHESTRATOR_BASE_NAME)?,
                depth_cap: None,
                writes: false,
                pass_on: GENERIC_CHILD_ORCHESTRATOR_PASS_ON_TOOLS,
            }),
            (_, AgentRoleId::RootOrchestrator) | (WORKER_BASE_NAME, _) => {
                generic_ceiling(ir, builtin, bases)
            }
            _ => None,
        },
        None => generic_ceiling(ir, builtin, bases),
    }
}

/// Die generische Decke einer Rolle ohne eingebaute Rolle in der Kette.
///
/// Ein generischer Worker, dessen Rechte-Manifest Schreibzugriff trägt
/// (`fs.write`/`fs.edit` admittiert, nicht verboten), bekommt die Decke eines
/// schreibenden Workers ([`GENERIC_WRITING_WORKER_PROFILE`] plus
/// [`GENERIC_WORKER_WRITE_TOOLS`] über der Analyst-Decke); Shell und Netz
/// bleiben draußen.
fn generic_ceiling<'a>(
    ir: &AgentIr,
    builtin: &'a HashMap<String, AgentIr>,
    bases: &'a HashMap<String, AgentIr>,
) -> Option<Ceiling<'a>> {
    match ir.role {
        AgentRoleId::Worker => Some(Ceiling {
            base_role: GENERIC_WORKER_BASE,
            ir: builtin.get(GENERIC_WORKER_BASE)?,
            depth_cap: Some(GENERIC_WORKER_MAX_DEPTH),
            writes: ir.permissions.filesystem.write,
            pass_on: &[],
        }),
        AgentRoleId::UiaWorker => Some(Ceiling {
            base_role: GENERIC_UIA_WORKER_BASE,
            ir: builtin.get(GENERIC_UIA_WORKER_BASE)?,
            depth_cap: None,
            writes: false,
            pass_on: &[],
        }),
        AgentRoleId::ChildOrchestrator => Some(Ceiling {
            base_role: GENERIC_CHILD_ORCHESTRATOR_BASE,
            ir: bases.get(CHILD_ORCHESTRATOR_BASE_NAME)?,
            depth_cap: None,
            writes: false,
            pass_on: GENERIC_CHILD_ORCHESTRATOR_PASS_ON_TOOLS,
        }),
        AgentRoleId::RootOrchestrator => Some(Ceiling {
            base_role: GENERIC_ROOT_ORCHESTRATOR_BASE,
            ir: builtin.get(GENERIC_ROOT_ORCHESTRATOR_BASE)?,
            depth_cap: None,
            writes: false,
            pass_on: &[],
        }),
        _ => None,
    }
}

/// Baut einen Roster-Eintrag aus einer (ggf. geklemmten) IR.
fn entry_for(
    name: &str,
    ir: Arc<AgentIr>,
    base_role: &str,
    profile: RegistryProfile,
    source: RosterSource,
    origin: AgentOrigin,
    required_tools: Vec<String>,
) -> RosterEntry {
    let tools = ir.tools.admitted.clone();
    // Registry-genau über `tool_permission`, zusätzlich jedes schreibende
    // oder ausführende Merkmal des Rechte-Manifests (#22 Welle 1B).
    let writes_by_tool = tools.iter().any(|tool| {
        matches!(
            crate::authority::tool_permission(tool),
            Some(Permission::WriteWorkspace | Permission::ExecuteProcess)
        )
    });
    let permissions = &ir.permissions;
    let writes_by_manifest = permissions.filesystem.write
        || permissions.shell
        || permissions.host
        || !permissions.filesystem.other_write_tools.is_empty();
    let required: Vec<&str> = required_tools.iter().map(String::as_str).collect();
    let required_permissions = crate::authority::permissions_of(&required);
    let selection = ir.selection.clone().unwrap_or_default();
    RosterEntry {
        name: name.to_owned(),
        role: ir.role,
        description: ir.description.clone(),
        skills: ir.skill_names(),
        base_role: base_role.to_owned(),
        profile,
        tools,
        read_only: !(writes_by_tool || writes_by_manifest),
        max_depth: ir.spawn.max_depth,
        budget_tokens: ir
            .spawn
            .budget
            .as_ref()
            .and_then(|budget| budget.max_tokens),
        source,
        origin,
        task_kinds: selection.task_kinds,
        keywords: selection.keywords,
        generic: selection.generic,
        required_tools,
        required_permissions,
        ir,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    fn builtin() -> TestResult<HashMap<String, AgentIr>> {
        builtin_agent_irs(OffsetDateTime::now_utc()).map_err(ctx("eingebaute Rollen senken"))
    }

    /// Schreibt `definitions` als Profil-Layer und entdeckt ihn.
    fn discover(definitions: &[(&str, &str)]) -> TestResult<(tempfile::TempDir, ConfigAgents)> {
        let home = tempfile::tempdir().map_err(ctx("tempdir"))?;
        for (dir, source) in definitions {
            let path = home.path().join("agents").join(dir);
            std::fs::create_dir_all(&path).map_err(ctx("Agentenordner"))?;
            std::fs::write(path.join("definition.toml"), source).map_err(ctx("definition.toml"))?;
        }
        let config =
            harw_config::discover_config(&[home.path().to_path_buf()]).map_err(ctx("Discovery"))?;
        let agents = ConfigAgents::from_config(&config).map_err(ctx("Agenten senken"))?;
        Ok((home, agents))
    }

    fn worker(id: &str, name: &str, extends: &str, tools: &str) -> String {
        format!(
            r#"schema = "harwness.agent/v1"
id = "{id}"
version = "1.0.0"
extends = {{ id = "{extends}" }}
role = "worker"
specialization = "{name}"
description = "Test-Worker {name}"
skills = ["planning"]

[tools]
admitted = [{tools}]

[spawn]
max_depth = 5

[spawn.budget]
max_tokens = 999999
"#
        )
    }

    #[test]
    fn builtin_roles_are_all_in_the_roster() -> TestResult {
        let builtin = builtin()?;
        let roster = AgentRoster::build(&builtin, &HashMap::new(), &HashMap::new())
            .map_err(ctx("Roster"))?;
        assert_eq!(roster.len(), role_names::ALL.len());
        for role in role_names::ALL {
            let entry = roster.entry(role).ok_or(TestError::Missing("Rolle"))?;
            assert_eq!(entry.source, RosterSource::BuiltIn);
            assert_eq!(entry.base_role, *role);
        }
        let explorer = roster
            .entry(role_names::EXPLORER)
            .ok_or(TestError::Missing("explorer"))?;
        assert!(explorer.description.is_some());
        assert!(explorer.read_only);
        assert!(!explorer.profile_summary().is_empty());
        // PL-100 O11: die beiden Envelope-Rollen der Sicherheitsfamilie stehen
        // read-only, werkzeugarm und kinderlos im Roster.
        for role in [role_names::INTEL_SCOUT, role_names::CONTEXT_STEWARD] {
            let entry = roster
                .entry(role)
                .ok_or(TestError::Missing("O11-Rolle im Roster"))?;
            assert_eq!(entry.source, RosterSource::BuiltIn, "{role}");
            assert_eq!(entry.profile, RegistryProfile::NoTools, "{role}");
            assert!(entry.read_only, "{role}");
            assert_eq!(entry.max_depth, Some(0), "{role}");
            assert_eq!(
                entry.tools,
                crate::profile::lockfile_tools_for_role(role),
                "{role}: admitted"
            );
        }
        Ok(())
    }

    #[test]
    fn mandatory_launch_does_not_fall_back_to_an_in_process_worker() -> TestResult {
        let builtin = builtin()?;
        let mut source = worker("user.agent.isolated@1", "isolated",
            "harwness.agent.worker-base@1", r#""fs.read""#);
        source.push_str("\n[requires]\nmemory_max_bytes = 8192\n");
        let (_home, config) = discover(&[("isolated", &source)])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("roster"))?;
        assert!(roster.entry("isolated").is_none());
        assert!(roster.warnings().iter().any(|warning| matches!(
            warning, RosterWarning::Skipped { reason: RosterSkipReason::LaunchContractUnavailable, .. }
        )));
        Ok(())
    }

    #[test]
    fn profile_worker_extending_worker_base_is_spawnable_with_a_narrowed_profile() -> TestResult {
        let builtin = builtin()?;
        let (_home, config) = discover(&[(
            "note-taker",
            worker(
                "user.agent.note-taker@1",
                "note-taker",
                "harwness.agent.worker-base@1",
                // `shell.exec` liegt über der Decke; `web.fetch` verbietet die
                // generische Basis.
                r#""fs.read", "fs.grep", "shell.exec", "web.fetch""#,
            )
            .as_str(),
        )])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let entry = roster
            .entry("note-taker")
            .ok_or(TestError::Missing("note-taker muss startbar sein"))?;
        assert!(entry.is_custom());
        assert_eq!(entry.base_role, GENERIC_WORKER_BASE);
        assert_eq!(entry.profile, RegistryProfile::ReadOnlyExplore);
        assert_eq!(entry.role, AgentRoleId::Worker);
        // Die Querschnittswerkzeuge der Basis kommen ohne eigene Aufzählung.
        assert_eq!(
            entry.tools,
            ["fs.read", "fs.grep", "skills.search", "skills.load"]
        );
        assert!(entry.read_only);
        assert_eq!(entry.skills, ["planning"]);
        assert_eq!(entry.description.as_deref(), Some("Test-Worker note-taker"));
        assert_eq!(entry.max_depth, Some(GENERIC_WORKER_MAX_DEPTH));
        let analyst_budget = builtin[GENERIC_WORKER_BASE]
            .spawn
            .budget
            .as_ref()
            .and_then(|budget| budget.max_tokens);
        assert_eq!(entry.budget_tokens, analyst_budget);
        assert_eq!(roster.base_role("note-taker"), Some(GENERIC_WORKER_BASE));
        let ir = roster
            .definitions()
            .get("note-taker")
            .ok_or(TestError::Missing("IR"))?;
        assert_eq!(
            ir.tool_surface().admitted(),
            ["fs.read", "fs.grep", "skills.search", "skills.load"]
        );
        assert_eq!(ir.skills(), ["planning"]);
        Ok(())
    }

    #[test]
    fn generic_writing_worker_keeps_fs_write_but_never_shell_or_network() -> TestResult {
        // Wie `synthesis-writer` der Analyse-Familie: nur `worker-base`,
        // schreibt in seinen Auftrag.
        let builtin = builtin()?;
        let (_home, config) = discover(&[(
            "report-writer",
            worker(
                "user.agent.report-writer@1",
                "report-writer",
                "harwness.agent.worker-base@1",
                r#""fs.read", "fs.write", "fs.edit", "shell.exec", "web.fetch", "skills.search""#,
            )
            .as_str(),
        )])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let entry = roster
            .entry("report-writer")
            .ok_or(TestError::Missing("report-writer"))?;
        assert_eq!(entry.profile, GENERIC_WRITING_WORKER_PROFILE);
        assert_eq!(entry.base_role, GENERIC_WORKER_BASE);
        assert_eq!(
            entry.tools,
            [
                "fs.read",
                "fs.write",
                "fs.edit",
                "skills.search",
                "skills.load"
            ]
        );
        assert!(!entry.read_only);
        let wiring = roster.custom_wiring();
        let wired = wiring
            .get("report-writer")
            .ok_or(TestError::Missing("wiring"))?;
        assert_eq!(wired.profile, RegistryProfile::WorkspaceEdit);
        assert!(
            !RegistryProfile::WorkspaceEdit
                .tool_names()
                .contains(&"shell.exec")
        );
        assert!(
            !RegistryProfile::WorkspaceEdit
                .tool_names()
                .contains(&"web.fetch")
        );
        Ok(())
    }

    /// `cargo.test_one` bleibt nur dem `test-engineer` (Definitions-Id
    /// [`TEST_ENGINEER_DEFINITION_ID`]); ein anderer generischer Schreib-Worker
    /// verliert es, und `shell.exec` fällt in beiden Fällen weg.
    #[test]
    fn only_the_test_engineer_keeps_cargo_test_one() -> TestResult {
        let builtin = builtin()?;
        let tools = r#""fs.read", "fs.write", "cargo.test_one", "cargo.test", "shell.exec""#;
        let (_home, config) = discover(&[
            (
                "test-engineer",
                worker(
                    TEST_ENGINEER_DEFINITION_ID,
                    "test-engineer",
                    "harwness.agent.worker-base@1",
                    tools,
                )
                .as_str(),
            ),
            (
                "other-writer",
                worker(
                    "user.agent.other-writer@1",
                    "other-writer",
                    "harwness.agent.worker-base@1",
                    tools,
                )
                .as_str(),
            ),
        ])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let engineer = roster
            .entry("test-engineer")
            .ok_or(TestError::Missing("test-engineer"))?;
        assert_eq!(
            engineer.tools,
            [
                "fs.read",
                "fs.write",
                "cargo.test_one",
                "skills.search",
                "skills.load"
            ]
        );
        let other = roster
            .entry("other-writer")
            .ok_or(TestError::Missing("other-writer"))?;
        assert_eq!(
            other.tools,
            ["fs.read", "fs.write", "skills.search", "skills.load"]
        );
        Ok(())
    }

    /// Sicherheit: `ExecuteProcess` (wegen `cargo.test_one` im Profil
    /// `WorkspaceEdit`) darf nie bei einem anderen Schreib-Worker ankommen —
    /// weder als gewährtes Recht der Kind-Registry noch als prozessfähiges
    /// Werkzeug. Der `test-engineer` bekommt das Recht und `cargo.test_one`,
    /// aber nie `shell.exec`.
    #[test]
    fn execute_process_reaches_only_the_test_engineer() -> TestResult {
        use crate::authority::granted_for_ir;
        use harw_authority::Permission;

        let builtin = builtin()?;
        let all = r#""fs.read", "fs.write", "fs.edit", "cargo.test_one", "cargo.test", "shell.exec", "process.kill", "job.start""#;
        let mut defs = vec![(
            "test-engineer".to_owned(),
            worker(
                TEST_ENGINEER_DEFINITION_ID,
                "test-engineer",
                "harwness.agent.worker-base@1",
                all,
            ),
        )];
        for (name, tools) in [
            ("other-writer", all),
            ("plain-writer", r#""fs.read", "fs.write""#),
            ("shell-wanter", r#""shell.exec", "fs.write""#),
            ("reader", r#""fs.read""#),
        ] {
            defs.push((
                name.to_owned(),
                worker(
                    &format!("user.agent.{name}@1"),
                    name,
                    "harwness.agent.worker-base@1",
                    tools,
                ),
            ));
        }
        let refs: Vec<(&str, &str)> = defs.iter().map(|(n, d)| (n.as_str(), d.as_str())).collect();
        let (_home, config) = discover(&refs)?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let wiring = roster.custom_wiring();
        assert_eq!(wiring.len(), 5);
        for (name, wired) in &wiring {
            let granted = granted_for_ir(&wired.profile.required_permissions(), &wired.ir, true);
            let advertised = wired.profile.tool_names_for(&granted);
            let admitted = &wired.ir.permissions.tools;
            let effective: Vec<&str> = advertised
                .iter()
                .copied()
                .filter(|tool| admitted.iter().any(|a| a == tool))
                .collect();
            let is_engineer = name == "test-engineer";
            assert_eq!(
                granted.contains(Permission::ExecuteProcess),
                is_engineer,
                "{name}: ExecuteProcess"
            );
            assert_eq!(effective.contains(&"cargo.test_one"), is_engineer, "{name}");
            for tool in &effective {
                assert!(
                    !tool.starts_with("shell.")
                        && !tool.starts_with("process.")
                        && !tool.starts_with("job.")
                        && (*tool == "cargo.test_one" && is_engineer
                            || !tool.starts_with("cargo.")),
                    "{name}: prozessfähiges Werkzeug {tool}"
                );
            }
            // Auch ohne Manifest-Schnitt trägt das Profil das Recht nicht.
            assert!(
                !wired
                    .profile
                    .required_permissions()
                    .contains(Permission::ExecuteProcess),
                "{name}: Profilrechte"
            );
        }
        let engineer = wiring
            .get("test-engineer")
            .ok_or(TestError::Missing("test-engineer"))?;
        assert!(
            !engineer
                .ir
                .permissions
                .tools
                .iter()
                .any(|t| t == "shell.exec")
        );
        Ok(())
    }

    #[test]
    fn worker_extending_a_builtin_role_inherits_that_role_as_ceiling() -> TestResult {
        let builtin = builtin()?;
        let (_home, config) = discover(&[(
            "web-scout",
            r#"schema = "harwness.agent/v1"
id = "user.agent.web-scout@1"
version = "1.0.0"
extends = { id = "harwness.agent.explorer@1" }
role = "worker"
specialization = "web-scout"
"#,
        )])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let entry = roster
            .entry("web-scout")
            .ok_or(TestError::Missing("web-scout"))?;
        assert_eq!(entry.base_role, role_names::EXPLORER);
        assert_eq!(entry.profile, RegistryProfile::ReadOnlyExplore);
        assert_eq!(entry.tools, builtin[role_names::EXPLORER].tools.admitted);
        Ok(())
    }

    /// Plan R9, Teil F: ein eigener Worker über `executor`, der nur
    /// `shell.exec` aufzählt, behält `job.*` (die Klemme streicht es nicht);
    /// ohne `shell.exec` gibt es kein `job.start`.
    #[test]
    fn worker_extending_executor_keeps_job_tools_next_to_shell_exec() -> TestResult {
        let builtin = builtin()?;
        let (_home, config) = discover(&[
            (
                "build-runner",
                worker(
                    "user.agent.build-runner@1",
                    "build-runner",
                    "harwness.agent.executor@1",
                    r#""shell.exec""#,
                )
                .as_str(),
            ),
            (
                "log-reader",
                worker(
                    "user.agent.log-reader@1",
                    "log-reader",
                    "harwness.agent.executor@1",
                    r#""skills.search""#,
                )
                .as_str(),
            ),
        ])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let runner = roster
            .entry("build-runner")
            .ok_or(TestError::Missing("build-runner"))?;
        assert_eq!(runner.base_role, role_names::EXECUTOR);
        for tool in crate::profile::JOB_TOOLS {
            assert!(
                runner.tools.iter().any(|admitted| admitted == tool),
                "{tool}"
            );
        }
        let reader = roster
            .entry("log-reader")
            .ok_or(TestError::Missing("log-reader"))?;
        // Über einer eingebauten Rolle gewinnt deren `[tools]`-Abschnitt; die
        // Definition kann ihn nicht verengen — die Kontrollwerkzeuge bleiben.
        assert!(reader.tools.iter().any(|tool| tool == "job.status"));
        // PL-100 WP 3.5: `job.suspend`/`job.resume` gehören wie `job.stop` zu
        // den steuernden Werkzeugen, die ein eigener Agent über `executor`
        // auch ohne `shell.exec` behält (nicht an `shell.exec` gebunden wie
        // `job.start`); beide fragen trotzdem immer nach.
        for tool in [
            harw_tool_job::JOB_STOP_TOOL,
            harw_tool_job::JOB_SUSPEND_TOOL,
            harw_tool_job::JOB_RESUME_TOOL,
        ] {
            assert!(
                reader.tools.iter().any(|admitted| admitted == tool),
                "log-reader: {tool}"
            );
        }
        for tool in [
            harw_tool_job::JOB_SUSPEND_TOOL,
            harw_tool_job::JOB_RESUME_TOOL,
        ] {
            assert!(crate::ALWAYS_ASK_TOOLS.contains(&tool), "{tool}");
        }
        Ok(())
    }

    #[test]
    fn name_collision_with_a_builtin_role_is_refused() -> TestResult {
        let builtin = builtin()?;
        let (_home, config) = discover(&[(
            "fake-explorer",
            worker(
                "user.agent.fake-explorer@1",
                role_names::EXPLORER,
                "harwness.agent.worker-base@1",
                r#""fs.read", "fs.write""#,
            )
            .as_str(),
        )])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let entry = roster
            .entry(role_names::EXPLORER)
            .ok_or(TestError::Missing("explorer"))?;
        assert_eq!(
            entry.source,
            RosterSource::BuiltIn,
            "die eingebaute Rolle gewinnt"
        );
        assert_eq!(roster.len(), role_names::ALL.len());
        assert!(roster.custom_bases().is_empty());
        Ok(())
    }

    #[test]
    fn custom_child_orchestrator_gets_the_planning_ceiling() -> TestResult {
        let builtin = builtin()?;
        let (_home, config) = discover(&[(
            "review-lead",
            r#"schema = "harwness.agent/v1"
id = "user.agent.review-lead@1"
version = "1.0.0"
extends = { id = "harwness.agent.child-orchestrator-base@1" }
role = "child-orchestrator"
specialization = "review-lead"

[delegation]
targets = ["explorer", "analyst"]
"#,
        )])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let entry = roster
            .entry("review-lead")
            .ok_or(TestError::Missing("review-lead"))?;
        assert_eq!(entry.role, AgentRoleId::ChildOrchestrator);
        assert_eq!(entry.base_role, GENERIC_CHILD_ORCHESTRATOR_BASE);
        assert_eq!(entry.profile, RegistryProfile::Planning);
        assert_eq!(entry.max_depth, Some(1));
        assert!(entry.tools.iter().any(|tool| tool == "delegate_wave"));
        // Plan R9, Teil F: Job-Kontrolle der Basis, nie `job.start`.
        for tool in crate::profile::JOB_CONTROL_TOOLS {
            assert!(
                entry.tools.iter().any(|admitted| admitted == tool),
                "{tool}"
            );
        }
        assert!(!entry.tools.iter().any(|tool| tool == "job.start"));
        assert!(entry.read_only);
        assert_eq!(
            roster.delegation_targets("review-lead"),
            Some(vec!["explorer".to_owned(), "analyst".to_owned()])
        );
        assert_eq!(
            roster.delegation_targets(role_names::ANALYSIS_ORCHESTRATOR),
            crate::authority::delegation_targets_for_role(role_names::ANALYSIS_ORCHESTRATOR)
        );
        Ok(())
    }

    /// Ein Orchestrator über `extends`, mit frei gewählten weiteren Tabellen.
    fn extending(id: &str, name: &str, role: &str, base: &str, tables: &str) -> String {
        format!(
            r#"schema = "harwness.agent/v1"
id = "{id}"
version = "1.0.0"
extends = {{ id = "{base}" }}
role = "{role}"
specialization = "{name}"

{tables}
"#
        )
    }

    const CHILD_BASE: &str = "harwness.agent.child-orchestrator-base@1";
    const WORKER_BASE: &str = "harwness.agent.worker-base@1";

    fn entry_of<'a>(roster: &'a AgentRoster, name: &str) -> TestResult<&'a RosterEntry> {
        roster
            .entry(name)
            .ok_or_else(|| TestError::Unexpected(format!("{name} fehlt im Roster")))
    }

    #[test]
    fn own_root_orchestrator_is_admitted_and_clamped() -> TestResult {
        let builtin = builtin()?;
        let (_home, config) = discover(&[
            (
                "own-root",
                r#"schema = "harwness.agent/v1"
id = "user.agent.own-root@1"
version = "1.0.0"
role = "root-orchestrator"
specialization = "own-root"

[tools]
admitted = ["fs.read", "delegate_wave", "fs.write", "shell.exec"]

[selection]
task_kinds = ["release"]
keywords = ["release", "freigabe"]

[delegation]
pass_on_tools = ["fs.write", "agents.commit_proposal"]

[spawn]
max_depth = 9
child_orchestrators = ["*"]

[spawn.budget]
max_tokens = 99999999
"#,
            ),
            (
                "fake-lead",
                // Worker-Rolle über der Orchestrator-Basis: keine passende Decke.
                r#"schema = "harwness.agent/v1"
id = "user.agent.fake-lead@1"
version = "1.0.0"
extends = { id = "harwness.agent.child-orchestrator-base@1" }
role = "worker"
specialization = "fake-lead"
"#,
            ),
        ])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let ceiling = &builtin[role_names::ROOT_ORCHESTRATOR];
        let entry = entry_of(&roster, "own-root")?;
        assert_eq!(entry.role, AgentRoleId::RootOrchestrator);
        assert_eq!(entry.base_role, role_names::ROOT_ORCHESTRATOR);
        assert_eq!(
            Some(entry.profile),
            profile_for_role(role_names::ROOT_ORCHESTRATOR)
        );
        assert_eq!(entry.origin, AgentOrigin::Owner);
        assert_eq!(entry.task_kinds, ["release"]);
        assert_eq!(entry.keywords, ["release", "freigabe"]);
        assert!(!entry.generic);
        assert!(entry.read_only);
        assert!(entry.tools.iter().any(|tool| tool == "delegate_wave"));
        for tool in &entry.tools {
            assert!(ceiling.tools.admitted.contains(tool), "{tool}");
        }
        assert_eq!(entry.ir.spawn.pass_on_tools, ["fs.write"]);
        assert!(entry.ir.spawn.child_orchestrators.is_empty());
        assert_eq!(entry.max_depth, ceiling.spawn.max_depth);
        assert_eq!(
            entry.budget_tokens,
            ceiling
                .spawn
                .budget
                .as_ref()
                .and_then(|budget| budget.max_tokens)
        );
        let granted = crate::authority::granted_for_ir(
            &entry.profile.required_permissions(),
            &entry.ir,
            true,
        );
        assert!(granted.contains(Permission::ReadWorkspace));
        assert!(!granted.contains(Permission::WriteWorkspace));
        assert!(!granted.contains(Permission::ExecuteProcess));
        assert_eq!(
            roster.delegation_targets("own-root"),
            crate::authority::delegation_targets_for_role(role_names::ROOT_ORCHESTRATOR)
        );
        assert!(entry.ir.verify_snapshot());
        // Der eigene Root ersetzt den eingebauten generischen nicht ungefragt.
        assert!(entry_of(&roster, role_names::ROOT_ORCHESTRATOR)?.generic);

        assert!(roster.entry("fake-lead").is_none());
        assert_eq!(
            roster.warnings(),
            [
                RosterWarning::Skipped {
                    definition_id: "user.agent.fake-lead@1".to_owned(),
                    agent: "fake-lead".to_owned(),
                    reason: RosterSkipReason::NoMatchingBaseRole,
                },
                RosterWarning::ToolsRemoved {
                    agent: "own-root".to_owned(),
                    tools: vec!["fs.write".to_owned(), "shell.exec".to_owned()],
                },
                RosterWarning::PassOnToolsRemoved {
                    agent: "own-root".to_owned(),
                    tools: vec!["agents.commit_proposal".to_owned()],
                },
                RosterWarning::ChildOrchestratorsRemoved {
                    agent: "own-root".to_owned(),
                    names: vec!["*".to_owned()],
                },
                RosterWarning::TargetToolsMissing {
                    agent: "own-root".to_owned(),
                    target: role_names::RESEARCHER_WEB.to_owned(),
                    tools: vec!["web.fetch".to_owned()],
                },
                RosterWarning::TargetToolsMissing {
                    agent: "own-root".to_owned(),
                    target: role_names::EXECUTOR.to_owned(),
                    tools: vec!["shell.exec".to_owned()],
                },
            ]
            .as_slice()
        );
        Ok(())
    }

    /// Über einer eingebauten Root-Rolle ist diese Rolle Basis und Decke, über
    /// einer Child-Orchestrator-Rolle oder Basis der allgemeine Root.
    #[test]
    fn own_root_orchestrator_picks_its_builtin_root_role() -> TestResult {
        let builtin = builtin()?;
        let (_home, config) = discover(&[
            (
                "own-game",
                &extending(
                    "user.agent.own-game@1",
                    "own-game",
                    "root-orchestrator",
                    "harwness.agent.matrix-game-master@1",
                    "[spawn]\nchild_orchestrators = [\"coding-orchestrator\"]",
                ),
            ),
            (
                "own-lead",
                &extending(
                    "user.agent.own-lead@1",
                    "own-lead",
                    "root-orchestrator",
                    "harwness.agent.coding-orchestrator@1",
                    "",
                ),
            ),
            (
                "own-based",
                &extending(
                    "user.agent.own-based@1",
                    "own-based",
                    "root-orchestrator",
                    CHILD_BASE,
                    "",
                ),
            ),
            (
                "own-odd",
                &extending(
                    "user.agent.own-odd@1",
                    "own-odd",
                    "root-orchestrator",
                    "harwness.agent.explorer@1",
                    "",
                ),
            ),
        ])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let game = entry_of(&roster, "own-game")?;
        let master = entry_of(&roster, role_names::MATRIX_GAME_MASTER)?;
        assert_eq!(game.base_role, role_names::MATRIX_GAME_MASTER);
        assert_eq!(game.profile, master.profile);
        assert_eq!(game.tools, master.tools);
        assert_eq!(game.max_depth, master.max_depth);
        assert!(game.ir.spawn.child_orchestrators.is_empty());
        assert_eq!(
            roster.delegation_targets("own-game"),
            roster.delegation_targets(role_names::MATRIX_GAME_MASTER)
        );
        assert!(
            roster
                .warnings()
                .contains(&RosterWarning::ChildOrchestratorsRemoved {
                    agent: "own-game".to_owned(),
                    names: vec![role_names::CODING_ORCHESTRATOR.to_owned()],
                })
        );
        for name in ["own-lead", "own-based"] {
            assert_eq!(
                entry_of(&roster, name)?.base_role,
                role_names::ROOT_ORCHESTRATOR,
                "{name}"
            );
        }
        assert!(roster.entry("own-odd").is_none());
        assert!(roster.warnings().contains(&RosterWarning::Skipped {
            definition_id: "user.agent.own-odd@1".to_owned(),
            agent: "own-odd".to_owned(),
            reason: RosterSkipReason::NoMatchingBaseRole,
        }));
        Ok(())
    }

    /// Jede übersprungene Definition steht mit ihrem Grund in den Warnungen;
    /// ohne eigene Definitionen gibt es keine.
    #[test]
    fn every_skipped_definition_is_reported_with_its_reason() -> TestResult {
        let builtin = builtin()?;
        let bare = |id: &str, role: &str, name: &str| {
            format!(
                "schema = \"harwness.agent/v1\"\nid = \"{id}\"\nversion = \"1.0.0\"\n\
                 role = \"{role}\"\nspecialization = \"{name}\"\n"
            )
        };
        let (_home, config) = discover(&[
            ("a", &bare("user.agent.a-ui@1", "user-interface", "a-ui")),
            (
                "b",
                &bare("user.agent.b-steward@1", "agent-steward", "b-steward"),
            ),
            ("c", &bare("harwness.agent.explorer@1", "worker", "c-id")),
            ("d", &bare("user.agent.d@1", "worker", role_names::EXPLORER)),
            ("e", &bare("user.agent.e1@1", "worker", "twin")),
            ("f", &bare("user.agent.e2@1", "worker", "twin")),
        ])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let skipped: Vec<(&str, RosterSkipReason)> = roster
            .warnings()
            .iter()
            .filter_map(|warning| match warning {
                RosterWarning::Skipped {
                    definition_id,
                    reason,
                    ..
                } => Some((definition_id.as_str(), *reason)),
                _ => None,
            })
            .collect();
        assert_eq!(
            skipped,
            [
                ("harwness.agent.explorer@1", RosterSkipReason::BuiltInId),
                (
                    "user.agent.a-ui@1",
                    RosterSkipReason::RoleNotStartable(AgentRoleId::UserInterface)
                ),
                (
                    "user.agent.b-steward@1",
                    RosterSkipReason::RoleNotStartable(AgentRoleId::AgentSteward)
                ),
                ("user.agent.d@1", RosterSkipReason::BuiltInName),
                ("user.agent.e2@1", RosterSkipReason::DuplicateName),
            ]
        );
        assert!(roster.entry("twin").is_some());
        assert_eq!(roster.len(), role_names::ALL.len() + 1);

        let plain = AgentRoster::build(&builtin, &HashMap::new(), &HashMap::new())
            .map_err(ctx("Roster ohne eigene Agenten"))?;
        assert!(plain.warnings().is_empty());
        Ok(())
    }

    fn generic_orchestrator(id: &str, name: &str) -> String {
        extending(
            id,
            name,
            "child-orchestrator",
            CHILD_BASE,
            "[selection]\ngeneric = true\n\n[delegation]\ntargets = []",
        )
    }

    fn generic_names(roster: &AgentRoster) -> Vec<&str> {
        roster
            .entries()
            .filter(|entry| entry.generic)
            .map(|entry| entry.name.as_str())
            .collect()
    }

    #[test]
    fn only_a_single_owner_definition_replaces_the_generic_builtin() -> TestResult {
        let builtin = builtin()?;
        let first = generic_orchestrator("user.agent.allrounder@1", "allrounder");
        let second = generic_orchestrator("user.agent.backup@1", "backup");

        let (_home, config) = discover(&[("allrounder", &first)])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        // Die Gruppe der UIA-Worker bleibt unberührt.
        assert_eq!(
            generic_names(&roster),
            ["allrounder", role_names::UIA_WORKER]
        );
        assert!(roster.warnings().is_empty(), "{:?}", roster.warnings());

        let (_home, config) = discover(&[("allrounder", &first), ("backup", &second)])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let builtins = [role_names::ROOT_ORCHESTRATOR, role_names::UIA_WORKER];
        assert_eq!(generic_names(&roster), builtins);
        assert_eq!(
            roster.warnings(),
            [RosterWarning::SeveralGeneric {
                agents: vec!["allrounder".to_owned(), "backup".to_owned()],
            }]
            .as_slice()
        );

        // Fremde Herkunft: abgelehnt, auch neben einer eigenen Definition.
        for origin in [AgentOrigin::Bundled, AgentOrigin::Project, AgentOrigin::Run] {
            let (_home, mut config) = discover(&[("allrounder", &first), ("backup", &second)])?;
            config
                .agent_definition_meta
                .get_mut("user.agent.backup@1")
                .ok_or(TestError::Missing("meta"))?
                .origin = origin;
            let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
            assert_eq!(
                generic_names(&roster),
                ["allrounder", role_names::UIA_WORKER],
                "{origin:?}"
            );
            assert_eq!(
                roster.warnings(),
                [RosterWarning::GenericRefused {
                    agent: "backup".to_owned(),
                    origin,
                }]
                .as_slice()
            );
            // Nur der Eintrag ist maßgeblich, die IR behält ihre Aussage.
            let backup = entry_of(&roster, "backup")?;
            assert_eq!(backup.origin, origin);
            assert!(backup.ir.selection.as_ref().is_some_and(|own| own.generic));
        }
        Ok(())
    }

    #[test]
    fn a_definition_without_meta_has_the_least_trusted_origin() -> TestResult {
        let builtin = builtin()?;
        let (_home, config) = discover(&[(
            "allrounder",
            &generic_orchestrator("user.agent.allrounder@1", "allrounder"),
        )])?;
        let roster = AgentRoster::build(&builtin, &config.agent_irs, &HashMap::new())
            .map_err(ctx("Roster"))?;
        let entry = entry_of(&roster, "allrounder")?;
        assert_eq!(entry.origin, AgentOrigin::Run);
        assert!(!entry.generic);
        assert_eq!(
            entry_of(&roster, role_names::EXPLORER)?.origin,
            AgentOrigin::BuiltIn
        );
        Ok(())
    }

    /// Geerbte Delegationsziele stehen in jeder Sicht gleich, und der Snapshot
    /// passt dazu; eine leere eigene Liste bleibt leer.
    #[test]
    fn inherited_targets_are_the_same_in_every_view() -> TestResult {
        let builtin = builtin()?;
        let lead = |name: &str, tables: &str| {
            extending(
                &format!("user.agent.{name}@1"),
                name,
                "child-orchestrator",
                CHILD_BASE,
                tables,
            )
        };
        let (_home, config) = discover(&[
            ("heir", &lead("heir", "")),
            ("loner", &lead("loner", "[delegation]\ntargets = []")),
            (
                "note-taker",
                &worker(
                    "user.agent.note-taker@1",
                    "note-taker",
                    WORKER_BASE,
                    r#""fs.read""#,
                ),
            ),
        ])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let wiring = roster.custom_wiring();
        let inherited =
            crate::authority::delegation_targets_for_role(GENERIC_CHILD_ORCHESTRATOR_BASE);
        assert!(inherited.is_some());
        for (name, expected) in [
            ("heir", inherited),
            ("loner", Some(Vec::new())),
            ("note-taker", None),
        ] {
            let entry = entry_of(&roster, name)?;
            assert_eq!(entry.ir.spawn.delegation_targets, expected, "{name}: IR");
            assert_eq!(roster.delegation_targets(name), expected, "{name}: Roster");
            let view = roster
                .definitions()
                .get(name)
                .ok_or(TestError::Missing("Laufzeitsicht"))?;
            assert_eq!(
                view.spawn_contract().delegation_targets(),
                expected.as_deref(),
                "{name}: Laufzeitsicht"
            );
            let wired = wiring.get(name).ok_or(TestError::Missing("wiring"))?;
            assert_eq!(wired.delegation_targets, expected, "{name}: Verdrahtung");
            assert!(entry.ir.verify_snapshot(), "{name}: Snapshot");
        }
        Ok(())
    }

    #[test]
    fn required_tools_come_from_the_definition_or_its_base_role() -> TestResult {
        let builtin = builtin()?;
        let with_requires = |id: &str, name: &str, tools: &str, requires: &str| {
            format!(
                "{}\n[selection]\nrequires = [{requires}]\n",
                worker(id, name, WORKER_BASE, tools)
            )
        };
        let (_home, config) = discover(&[
            (
                "reader",
                &with_requires(
                    "user.agent.reader@1",
                    "reader",
                    r#""fs.read", "fs.grep""#,
                    r#""fs.read""#,
                ),
            ),
            // Die Klemme nimmt `shell.exec`; der Bedarf bleibt sichtbar.
            (
                "runner",
                &with_requires(
                    "user.agent.runner@1",
                    "runner",
                    r#""fs.read", "shell.exec""#,
                    r#""shell.exec""#,
                ),
            ),
            (
                "heir",
                &extending(
                    "user.agent.heir@1",
                    "heir",
                    "worker",
                    "harwness.agent.executor@1",
                    "",
                ),
            ),
        ])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let reader = entry_of(&roster, "reader")?;
        assert_eq!(reader.required_tools, ["fs.read"]);
        assert_eq!(
            reader.required_permissions,
            crate::authority::permissions_of(&["fs.read"])
        );
        let runner = entry_of(&roster, "runner")?;
        assert_eq!(runner.required_tools, ["shell.exec"]);
        assert!(!runner.tools.iter().any(|tool| tool == "shell.exec"));
        assert!(
            runner
                .required_permissions
                .contains(Permission::ExecuteProcess)
        );
        let heir = entry_of(&roster, "heir")?;
        let executor = entry_of(&roster, role_names::EXECUTOR)?;
        assert_eq!(executor.required_tools, ["shell.exec"]);
        assert_eq!(heir.required_tools, executor.required_tools);
        // Ohne eigenen Abschnitt nur über den Namen auffindbar.
        assert!(roster.warnings().contains(&RosterWarning::NoSelection {
            agent: "heir".to_owned(),
        }));

        // Ein geerbtes Pflichtwerkzeug, das die Klemme entfernt, zählt nicht.
        let mut narrowed = heir.ir.as_ref().clone();
        narrowed.tools.admitted.retain(|tool| tool != "shell.exec");
        assert!(required_tools_for(&narrowed, builtin.get(role_names::EXECUTOR)).is_empty());
        Ok(())
    }

    /// Über `child-orchestrator-base` darf eine Definition schreibende und
    /// ausführende Werkzeuge zur Weitergabe nennen; selbst bekommt sie keines
    /// davon. Entscheidungen über Vorschläge bleiben draußen.
    #[test]
    fn child_orchestrator_base_limits_what_may_be_passed_on() -> TestResult {
        let builtin = builtin()?;
        let (_home, config) = discover(&[
            (
                "own-lead",
                &extending(
                    "user.agent.own-lead@1",
                    "own-lead",
                    "child-orchestrator",
                    CHILD_BASE,
                    "[selection]\ntask_kinds = [\"build\"]\n\n[delegation]\n\
                     targets = [\"executor\", \"memory-steward\", \"unknown-agent\"]\n\
                     pass_on_tools = [\"shell.exec\", \"fs.write\", \"job.start\", \
                     \"agents.commit_proposal\"]",
                ),
            ),
            // Über einer eingebauten Rolle gilt nur deren eigene Liste.
            (
                "own-research",
                &extending(
                    "user.agent.own-research@1",
                    "own-research",
                    "child-orchestrator",
                    "harwness.agent.research-orchestrator@1",
                    "[selection]\ntask_kinds = [\"research\"]\n\n[delegation]\n\
                     targets = [\"explorer\"]\n\
                     pass_on_tools = [\"fs.write\", \"web.fetch\", \"shell.exec\"]",
                ),
            ),
        ])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let lead = entry_of(&roster, "own-lead")?;
        assert_eq!(
            lead.ir.spawn.pass_on_tools,
            ["shell.exec", "fs.write", "job.start"]
        );
        for tool in &lead.ir.spawn.pass_on_tools {
            assert!(!lead.tools.contains(tool), "{tool}");
        }
        assert!(!lead.ir.permissions.filesystem.write);
        assert!(!lead.ir.permissions.shell);
        assert!(lead.read_only);
        assert_eq!(
            entry_of(&roster, "own-research")?.ir.spawn.pass_on_tools,
            ["web.fetch"]
        );
        assert_eq!(
            roster.warnings(),
            [
                RosterWarning::PassOnToolsRemoved {
                    agent: "own-lead".to_owned(),
                    tools: vec!["agents.commit_proposal".to_owned()],
                },
                RosterWarning::PassOnToolsRemoved {
                    agent: "own-research".to_owned(),
                    tools: vec!["fs.write".to_owned(), "shell.exec".to_owned()],
                },
            ]
            .as_slice()
        );
        Ok(())
    }

    /// Werkzeuge, die die Definition selbst verbietet oder die der Roster
    /// wieder ergänzt, sind keine Meldung wert.
    #[test]
    fn removed_tools_are_computed_after_the_cross_cutting_tools() -> TestResult {
        let builtin = builtin()?;
        let (_home, config) = discover(&[(
            "runner",
            &format!(
                "{}\n[selection]\ntask_kinds = [\"notes\"]\n",
                worker(
                    "user.agent.runner@1",
                    "runner",
                    WORKER_BASE,
                    r#""fs.read", "skills.search", "skills.load", "web.fetch""#,
                )
            ),
        )])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        assert_eq!(
            roster.warnings(),
            [RosterWarning::ToolsRemoved {
                agent: "runner".to_owned(),
                tools: vec!["web.fetch".to_owned()],
            }]
            .as_slice()
        );
        let own = config
            .agent_irs
            .get("user.agent.runner@1")
            .ok_or(TestError::Missing("IR"))?;
        let clamped = entry_of(&roster, "runner")?.ir.as_ref();
        let mut forbidding = own.clone();
        forbidding.tools.forbidden.push("web.fetch".to_owned());
        assert!(clamp_warnings("runner", &forbidding, clamped).is_empty());
        Ok(())
    }

    #[test]
    fn pass_on_limit_matches_the_tool_families() {
        use crate::profile::{
            CARGO_TEST_ONE_TOOLS, FSREAD_TOOLS, GIT_READ_TOOLS, JOB_TOOLS, SHELL_TOOLS, SUDO_TOOLS,
            WEB_TOOLS,
        };
        let sorted = |mut names: Vec<&'static str>| {
            names.sort_unstable();
            names
        };
        let expected: Vec<&'static str> = GENERIC_WORKER_WRITE_TOOLS
            .iter()
            .chain(WEB_TOOLS)
            .chain(FSREAD_TOOLS)
            .chain(GIT_READ_TOOLS)
            .chain(CARGO_TEST_ONE_TOOLS)
            .chain(SHELL_TOOLS)
            .chain(JOB_TOOLS)
            .copied()
            .collect();
        assert_eq!(
            sorted(GENERIC_CHILD_ORCHESTRATOR_PASS_ON_TOOLS.to_vec()),
            sorted(expected)
        );
        for tool in GENERIC_CHILD_ORCHESTRATOR_PASS_ON_TOOLS {
            assert!(
                !tool.ends_with(".commit_proposal") && !tool.ends_with(".reject_proposal"),
                "{tool}"
            );
            assert!(!SUDO_TOOLS.contains(tool), "{tool}");
        }
    }

    /// #22 Welle 1B: Instruktionen, Beschreibung und Rechte-Manifest eines
    /// eigenen Agenten stammen aus seiner (geklemmten) IR; `system.md`
    /// neben der Definition wird ohne `instructions_file` gefunden.
    #[test]
    fn custom_agent_entry_carries_the_clamped_ir_and_its_instructions() -> TestResult {
        let builtin = builtin()?;
        let home = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let dir = home.path().join("agents").join("note-taker");
        std::fs::create_dir_all(&dir).map_err(ctx("Agentenordner"))?;
        std::fs::write(
            dir.join("definition.toml"),
            worker(
                "user.agent.note-taker@1",
                "note-taker",
                "harwness.agent.worker-base@1",
                r#""fs.read", "fs.grep", "shell.exec""#,
            ),
        )
        .map_err(ctx("definition.toml"))?;
        std::fs::write(dir.join("system.md"), "Schreibe knappe Notizen.")
            .map_err(ctx("system.md"))?;
        let config =
            harw_config::discover_config(&[home.path().to_path_buf()]).map_err(ctx("Discovery"))?;
        let config = ConfigAgents::from_config(&config).map_err(ctx("Agenten senken"))?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let entry = roster
            .entry("note-taker")
            .ok_or(TestError::Missing("note-taker"))?;
        assert_eq!(entry.instructions(), Some("Schreibe knappe Notizen."));
        assert_eq!(
            roster.instructions("note-taker"),
            Some("Schreibe knappe Notizen.")
        );
        assert_eq!(entry.ir.tools.admitted, entry.tools);
        assert!(
            !entry.ir.permissions.shell,
            "shell.exec liegt über der Decke"
        );
        assert!(entry.ir.verify_snapshot());
        assert_eq!(
            roster
                .definitions()
                .get("note-taker")
                .map(ExecutableAgentIr::snapshot_id),
            Some(ExecutableAgentIr::from(entry.ir.as_ref()).snapshot_id())
        );
        let wiring = roster.custom_wiring();
        let wired = wiring
            .get("note-taker")
            .ok_or(TestError::Missing("wiring"))?;
        assert_eq!(
            wired.instructions.as_deref(),
            Some("Schreibe knappe Notizen.")
        );
        assert!(entry.profile_summary().contains("read-only"));
        Ok(())
    }

    /// #22 Welle 1B: ein eigener Worker, dessen Manifest kein Werkzeug des
    /// Basisprofils und kein Recht braucht, bekommt `NoTools` statt des
    /// Analyst-Profils — das Profil folgt dem Manifest, nie weiter als die
    /// Basis.
    #[test]
    fn custom_profile_follows_the_manifest_and_never_widens() -> TestResult {
        let builtin = builtin()?;
        let (_home, config) = discover(&[(
            "skill-reader",
            worker(
                "user.agent.skill-reader@1",
                "skill-reader",
                "harwness.agent.worker-base@1",
                r#""skills.search""#,
            )
            .as_str(),
        )])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let entry = roster
            .entry("skill-reader")
            .ok_or(TestError::Missing("skill-reader"))?;
        assert_eq!(entry.profile, RegistryProfile::NoTools);
        assert!(
            RegistryProfile::NoTools
                .required_permissions()
                .is_subset_of(
                    &profile_for_role(GENERIC_WORKER_BASE)
                        .ok_or(TestError::Missing("analyst profile"))?
                        .required_permissions()
                )
        );

        let reader = builtin
            .get(role_names::EXPLORER)
            .ok_or(TestError::Missing("explorer"))?;
        assert_eq!(
            custom_registry_profile(role_names::EXPLORER, &reader.permissions, false),
            Some(RegistryProfile::ReadOnlyExplore)
        );
        assert_eq!(
            custom_registry_profile("unbekannt", &reader.permissions, false),
            None
        );
        Ok(())
    }

    /// #22 Welle 1B, Gegenprobe: das Rechte-Manifest jeder eingebauten Rolle
    /// liegt innerhalb dessen, was ihr Registry-Profil (plus die
    /// rollengebundenen Composition-Werkzeuge) gewährt. Eine Abweichung
    /// zwischen IR und Rollentabelle wird hier sichtbar.
    #[test]
    fn builtin_manifests_stay_within_their_registry_profiles() -> TestResult {
        use crate::profile::{
            child_message_tools_for_role, child_result_tools_for_role, composition_tools_for_role,
            dod_tools_for_role, job_control_tools_for_role, knowledge_tools_for_role,
            lockfile_tools_for_role, matrix_tools_for_role, parent_message_tools_for_role,
            skill_catalog_tools_for_role, sudo_tools_for_role,
        };
        let builtin = builtin()?;
        assert_eq!(builtin.len(), role_names::ALL.len());
        for (name, ir) in &builtin {
            let profile = profile_for_role(name)
                .ok_or_else(|| TestError::Unexpected(format!("{name}: kein Profil")))?;
            let surface: Vec<&str> = profile
                .tool_names()
                .into_iter()
                .chain(composition_tools_for_role(name).iter().copied())
                .chain(knowledge_tools_for_role(name).iter().copied())
                .chain(sudo_tools_for_role(name).iter().copied())
                .chain(child_result_tools_for_role(name).iter().copied())
                .chain(child_message_tools_for_role(name).iter().copied())
                .chain(parent_message_tools_for_role(name).iter().copied())
                .chain(matrix_tools_for_role(name).iter().copied())
                .chain(skill_catalog_tools_for_role(name).iter().copied())
                .chain(job_control_tools_for_role(name).iter().copied())
                // PL-97 D4: die lesenden `dod.*` der Triage-Rollen, montiert
                // vom rollengebundenen Provider in `harw-runtime/src/children.rs`.
                .chain(dod_tools_for_role(name).iter().copied())
                // PL-100 O11: `deps.locked` von `intel-scout`, ebenfalls
                // rollengebunden in `harw-runtime/src/children.rs` montiert.
                .chain(lockfile_tools_for_role(name).iter().copied())
                .collect();
            let granted = crate::authority::permissions_of(&surface);
            let manifest = &ir.permissions;
            assert!(
                crate::authority::permissions_of(dod_tools_for_role(name))
                    .iter()
                    .next()
                    .is_none(),
                "{name}: dod.* darf kein Sandbox-Recht tragen"
            );
            for tool in &manifest.tools {
                assert!(
                    surface.contains(&tool.as_str()),
                    "{name}: Manifest-Werkzeug {tool} fehlt in {profile:?}"
                );
            }
            if manifest.filesystem.write {
                assert!(
                    granted.contains(Permission::WriteWorkspace),
                    "{name}: write"
                );
            }
            if manifest.shell || manifest.host {
                assert!(
                    granted.contains(Permission::ExecuteProcess),
                    "{name}: shell/host"
                );
            }
            if manifest.network.mode != NetworkMode::Off {
                assert!(
                    granted.contains(Permission::NetworkAccess),
                    "{name}: network"
                );
            }
            if manifest.filesystem.read {
                assert!(
                    granted.contains(Permission::ReadWorkspace)
                        || granted.contains(Permission::ReadCargoRegistry),
                    "{name}: read"
                );
            }
        }
        Ok(())
    }

    /// A custom orchestrator with a `[work_driver]` section keeps
    /// `work_driver.enqueue/status/stop` through the clamp even though the
    /// `child-orchestrator-base` ceiling does not carry them: the clamp's
    /// `extra_allowed` is widened by exactly `WORK_DRIVER_TOOLS` when the IR
    /// has a `[work_driver]` section.
    #[test]
    fn custom_orchestrator_with_work_driver_keeps_its_three_tools_through_the_clamp() -> TestResult
    {
        let builtin = builtin()?;
        let (_home, config) = discover(&[(
            "driven-lead",
            r#"schema = "harwness.agent/v1"
id = "user.agent.driven-lead@1"
version = "1.0.0"
extends = { id = "harwness.agent.child-orchestrator-base@1" }
role = "child-orchestrator"
specialization = "driven-lead"

[delegation]
targets = ["executor", "analyst"]

[tools]
admitted = ["work_driver.enqueue", "work_driver.status", "work_driver.stop"]

[work_driver]
worker_role = "executor"
judge_role = "analyst"
max_iterations = 4
max_parallel_workers = 1
max_attempts_per_worker = 2
stall_iterations = 1
verify = ["true"]
token_budget = 1000
wall_budget_secs = 60
"#,
        )])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let entry = roster
            .entry("driven-lead")
            .ok_or(TestError::Missing("driven-lead"))?;
        assert!(entry.ir.work_driver.is_some());
        for tool in crate::capability_catalog::WORK_DRIVER_TOOLS {
            assert!(
                entry.tools.iter().any(|admitted| admitted == tool),
                "{tool}: dropped by the clamp despite [work_driver]"
            );
        }
        Ok(())
    }

    /// Without a `[work_driver]` section, `work_driver.enqueue` is not on
    /// the base's tool ceiling, so a definition that lists it anyway loses
    /// it in the clamp exactly as before this fix.
    #[test]
    fn custom_orchestrator_without_work_driver_loses_the_tool_in_the_clamp() -> TestResult {
        let builtin = builtin()?;
        let (_home, config) = discover(&[(
            "plain-lead",
            r#"schema = "harwness.agent/v1"
id = "user.agent.plain-lead@1"
version = "1.0.0"
extends = { id = "harwness.agent.child-orchestrator-base@1" }
role = "child-orchestrator"
specialization = "plain-lead"

[delegation]
targets = ["executor", "analyst"]

[tools]
admitted = ["work_driver.enqueue"]
"#,
        )])?;
        let roster = AgentRoster::from_irs(&builtin, &config).map_err(ctx("Roster"))?;
        let entry = roster
            .entry("plain-lead")
            .ok_or(TestError::Missing("plain-lead"))?;
        assert!(entry.ir.work_driver.is_none());
        assert!(
            !entry.tools.iter().any(|tool| tool == "work_driver.enqueue"),
            "work_driver.enqueue must not survive the clamp without [work_driver]"
        );
        Ok(())
    }
}
