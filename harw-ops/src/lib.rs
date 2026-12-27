//! `harw-ops` — konkrete Operationen (Commands + Modell-Tools) für Harwness.
//!
//! Diese Crate enthält die Kern-Operationen, die über den
//! [`harw_operations::Operation`]-Contract exponiert werden. Jede Operation
//! lebt in ihrer eigenen Datei und nutzt das `#[operation(...)]`-Makro aus
//! [`harw_macros`], um sowohl den [`harw_operations::Operation`]-Impl als auch
//! die zugehörige [`harw_operations::OperationMeta`] zu generieren.
//!
//! # Verantwortungsbereich
//! - Definiert die konkreten Op-Structs (z. B. `HelpOperation`, `StatusOperation`).
//! - Erzeugt statische [`harw_operations::OperationMeta`] mit Surface-Matrix
//!   gemäß Plan v2 (Command / ModelTool / Approval / ReadOnly / Visibility).
//! - Kennt **keine** Registry- oder Adapter-Logik — die Ops werden extern
//!   registriert (z. B. via `inventory::submit!` durch Extension-Crate).
//!
//! # Op-Set
//! **Grundausstattung** ([`register_all`], 66 Ops): `help`, `status`, `settings`, `proactive`, `quit`,
//! `new`, `work`, `work.result`, `ps`, `attach`, `stop`, `diff`, `agent`, `skills`, `plugins`,
//! `model`, `provider`, `uia-model`, `uia-provider`, `permissions`, `compact`, `budget`,
//! `memory`, `effort`, `mode`, `context-proposal`, `approval.pending`,
//! `approval.resolve`, `agents.graph`, `add-workdir`, `export`, `usage`, `bug-report`,
//! `approve`, `deny`, `review`, `cancel`, `retry`, `provider-concurrency`,
//! `uia-worker-model`, `uia-effort`, `sandbox-lease`, `models`, `workbench`,
//! `kanban`, `diary`, `palace`, `dream`, `learn`, `matrix`, `jobs`, `dod`,
//! `security.events.list`, `security.findings.list`, `security.freeze.list`,
//! `security.samples.list`, `security.verdicts.list` (lesende Web-Ansichten),
//! `dod.status`, `dod.findings`, `dod.sensors`, `tool.index`, `tool.describe`, `tool.discover`, `image.inspect`.
//! `dod` (PL-97 D3, siehe `crate::dod`-Moduldoku) ist die Operator-Fläche
//! `/dod` über die Harw-DoD-Suite; `dod.status`/`dod.findings`/`dod.sensors`
//! sind ihre lesenden Modell-Werkzeuge ohne Freigabe. Keine davon schreibt
//! DoD-Zustand oder erreicht Warden bzw. Eskalation (Invariante S1); die
//! Dienststeuerung gibt es nur als root-CLI `harw dod`. Die lesenden
//! Triage-Werkzeuge `dod.finding`/`dod.related`/`dod.labels` (PL-100 WP1.2,
//! `dod::dod_triage_operations`) stehen bewusst **nicht** in
//! [`register_all`]: eine Root-Session behält genau die drei `dod.*` oben
//! (PL-100 O8, Werkzeugbudget G1); nur die vier `security-*-triage`-Kinder
//! bekommen sie (`harw-runtime/src/children.rs`); der Werkzeug-Index
//! beschreibt sie direkt aus `dod::dod_triage_operations`, ohne sie zu
//! registrieren (`tool_index_op::known_specs`).
//! `tool.index` (PL-97 B2, siehe `crate::tool_index_op`) ist das lesende
//! Modell-Werkzeug über den Werkzeug-Index (Familien, Klassen, verknüpfte
//! Skills, erste Sätze der echten Beschreibungen) ohne Freigabe.
//! `uia-worker-model` (Welle 2, harw-ops/src/model.rs) und `uia-effort`
//! (harw-ops/src/effort.rs) waren implementiert, aber bis zu diesem Knoten
//! nicht in `register_all` eingetragen — dadurch existierten `/uia-worker-model`
//! und `/uia-effort` in der TUI nicht, obwohl der Picker für
//! `/uia-worker-model` bereits `switch <id>` dagegen sendet. Sie sind
//! strukturelle Zwillinge von `uia-model`/`uia-provider`: eigene, vom
//! Session-Default unabhängige Pins (`uia_worker_model`/`uia_effort`), die
//! erst ab der nächsten UIA-Worker-Sitzung wirken.
//! `provider-concurrency` (Welle 6b) zeigt/verstellt die harte,
//! client-seitige Nebenläufigkeitsgrenze eines Providers live und ist —
//! anders als `provider`, das bewusst kein `model_tool` trägt — auch der UIA
//! zugänglich, damit sie selbst auf wiederholte HTTP-429-Antworten reagieren
//! kann (siehe `crate::provider`-Moduldoku).
//! `bug-report` schreibt einen minimalen, manuell ausgelösten lokalen
//! Bug-Report nach `<home>/bug-report/` (kein Netzwerk-Versand) — die
//! automatische Incident-Erkennung ist ein separates, noch ausstehendes
//! Arbeitspaket, siehe `crate::bug_report`-Moduldoku.
//! `approve`/`deny`/`review`/`cancel`/`retry` (Interaktionsvertrag §2.3/§4)
//! bilden die Genehmigungs-Befehlsgruppe: `approve` genehmigt einen wegen
//! einer Freigabe blockierten Job (`JobStore::unblock`, inklusive Akteur und
//! optionalem Freitext als Audit-Sidecar, siehe `crate::approve`-Moduldoku),
//! `deny` lehnt ihn ab — über `JobStore::deny_blocked` für einen `Blocked`-Job,
//! sonst über `JobStore::cancel` (siehe `crate::deny`-Moduldoku) —, `review`
//! zeigt den vollständigen Job-Zustand, `cancel` bricht ihn ab (siehe
//! `crate::cancel`-Moduldoku zum Verhältnis zu `stop`), `retry` fordert einen
//! terminal `Failed`/`Cancelled`-Job über `JobStore::retry` erneut an, mit
//! typisiertem Fehler statt stillem Requeue, sobald die Retry-Policy erschöpft
//! ist (siehe `crate::retry`-Moduldoku). Keine der fünf trägt ein `ModelTool`
//! außer `cancel` (siehe die jeweilige Moduldoku): das laufende Modell darf
//! eine gegen seine eigenen Werkzeugaufrufe gerichtete Genehmigungs-
//! entscheidung nicht selbst treffen.
//! `uia-model`/`uia-provider` are structural twins of `model`/`provider` that
//! read/write `uia_model`/`uia_provider` instead of
//! `default_model`/`default_provider`, so the UIA can pin its own selection
//! independent of the session default.
//! `sandbox-lease` ist der
//! einzige Weg, über den ein Modell selbst eine Host-Freigabe für
//! `shell.exec` anfordern kann: der Bestätigungsdialog, den es auslöst, ist
//! die Freigabe selbst, deshalb trägt sein `model_tool` bewusst `approval =
//! "none"` — anders als jede andere mutierende Operation dieser Crate. Sie
//! benötigt einen `Arc<harw_tool_shell::HostPermitHandles>`-Service im
//! `OpContext` (siehe `crate::sandbox_lease`-Moduldoku); ohne ihn meldet sie
//! das statt eine Freigabe vorzutäuschen.
//! `usage` liest `harw_core::state_store::SessionStateSnapshot::total_usage`
//! über `harw_core_bridge::OpContextCoreExt::state_store` — reine
//! Session-Introspektion wie `mode`/`context-proposal`, deshalb ebenfalls
//! Grundausstattung statt Planungsfläche.
//! `add-workdir` (Slice B4, Contract §2 A8) legt eine zusätzliche
//! Workspace-Wurzel für die Sitzung frei (`harw_sandbox::ExtraRootsCell`),
//! optional dauerhaft fürs Projekt gemerkt; `export` (Slice B4, „Nachträgliche
//! Entscheidungen") liefert nur den `data`-Marker für den TUI-Exportdialog
//! (siehe `crate::export`-Moduldoku) — beide sind Sitzungs-/Oberflächen-
//! Steuerung wie `mode`, nicht Recherche/Plan, und stehen deshalb in der
//! Grundausstattung statt hinter dem `[tools.plan]`-Gate.
//! `context-proposal` (Knoten AW5-09) steht hier statt in
//! der Planungsfläche, weil es genau wie `/mode` keine Recherche/Plan-Aktion
//! ist, sondern eine Operator-Governance-Fläche auf
//! `harw_knowledge::context_proposal::ContextProposal` (list/view/accept/reject;
//! „annehmen" markiert, wendet nie an) — sie gehört nicht zum
//! `explore`/`research_*`/`plan`/`goal`/`analyze`-Controller-Kreis und darf
//! deshalb nicht hinter dem `[tools.plan] enabled`-Gate verschwinden. Sie
//! benötigt einen `Arc<harw_knowledge::KnowledgeStore>`-Service im `OpContext`.
//! `approval.pending`/`approval.resolve` (siehe `approval`-Moduldoku) machen
//! die Bestätigungsfläche über `Surface::Web` erreichbar — sie tragen aus
//! demselben Grund keine `ModelTool`-Fläche wie `mode`/`context-proposal`
//! (das laufende Modell darf seine eigene Bestätigungsfläche nicht bedienen)
//! und stehen ebenfalls in der Grundausstattung, nicht hinter dem
//! `[tools.plan]`-Gate.
//!
//! **Infrastrukturfläche** ([`infra::register_infrastructure`], 4 Ops, nur
//! mit `[infrastructure]`): `infra.status`, `infra.health`,
//! `infra.auth.keys.describe`, `infra.auth.keys.rotate`. Nicht Teil von
//! [`register_all`] — die Runtime registriert sie über ihren
//! `InfrastructureContributor`, sobald die Sektion konfiguriert ist. Keine
//! davon trägt eine `ModelTool`-Fläche (siehe `infra`-Moduldoku).
//!
//! **Gateway-Fläche** ([`gateway_ops::register_gateway`], 10 Ops, nur mit
//! Gateway-Port; [`gateway_ops::register_gateway_diagnostics`], 4 Ops): die
//! `gateway.*`-Operationen des R18-Vertrags (Status, Verbindungen, Sitzungen,
//! Listener, Werkzeuge lesen; Verbindung widerrufen, Draining, Listener
//! schalten, Werkzeug-Freigaben ersetzen/verengen) plus die Diagnose ohne
//! Port: `gateway.health`/`gateway.logs` (lokales harw-Home) und
//! `gateway.channels.list`/`gateway.channels.connect_info`
//! (Kanal-Konfiguration). Nicht Teil von [`register_all`] — die Runtime
//! registriert sie über ihre Gateway-Contributors nur für eine UIA-Wurzel.
//! Lesende tragen eine freie
//! `ModelTool`-Fläche, mutierende `approval = "always"` (siehe
//! `gateway_ops`-Moduldoku und die Regel in der `infra`-Moduldoku).
//!
//! **Planungsfläche** ([`register_plan_tools`], 7 Ops, hinter dem
//! `[tools.plan] enabled`-Gate): `plan`, `goal`, `explore`, `research`,
//! `research_deps`, `research_web`, `analyze`. Sie bilden zusammen den
//! Controller-Kreis — Recherche erzeugt Findings, `plan reconcile` macht
//! Evidenz daraus, `goal check` wertet sie gegen die Kriterien aus.
//!
//! **Intent-Zyklus-Fläche** ([`register_intent_cycle_tools`], 5 Ops, hinter
//! demselben Gate): `intent_cycle.start`, `intent_cycle.status`,
//! `intent_cycle.list`, `intent_cycle.stop` (PL-90, siehe
//! `intent_cycle`-Moduldoku) mit Modell-Tool- und Web-Flächen sowie die
//! reine Befehls-Operation `intent_cycle` (`/cycle list|status|stop`, nur
//! TUI/CLI, Operator-Stufe). Das Modell stoppt einen Zyklus weiterhin nur über
//! das freigabepflichtige `intent_cycle.stop`.
//!
//! **WorkDriver-Fläche** ([`register_work_driver_tools`], 3 Ops, hinter
//! demselben Gate): `work_driver.enqueue`, `work_driver.status`,
//! `work_driver.stop`. Nur Modell-Tool- und Web-Flächen, bewusst kein
//! Command (siehe `work_driver`-Moduldoku).
//!
//! **Einrichtungsvorschläge** ([`setup::operations`], 2 Ops): `setup.check` und
//! `setup.propose` sind nicht Teil von [`register_all`]; allein `harw-cli`
//! registriert sie, und zwar nur in der freigegebenen Arbeitssitzung einer
//! persönlichen UIA.
//!
//! # Web-Fläche (`Surface::Web`) — nach welcher Regel entschieden wurde
//! `Surface::Web` existiert seit UI-00 (samt `WebAdapter`/`WebRouteTable` in
//! `harw-operations`), wurde aber von keiner Operation deklariert — der
//! `#[operation(...)]`-Makro kannte bis zu diesem Knoten kein `web(...)`-
//! Unterattribut überhaupt (siehe `harw-macros/src/operation.rs`). **Eine
//! Web-Fläche ist kein Automatismus.** Sie wird nicht vergeben, weil eine
//! Operation zufällig ein `Command`- oder `ModelTool`-Surface trägt, sondern
//! nur, wenn sich für genau diese Operation begründen lässt:
//!
//! 1. **Ist sie wirklich lesend?** `method: WebMethod::Get` steht nur an
//!    Operationen, deren Rumpf nachweislich nichts verändert (reine
//!    Auflistungen, Ansichten, read-only-Kindagenten). Ein `GET`, das mutiert,
//!    wird von Zwischenschichten (Prefetch, Retry, Cache) still ausgenutzt.
//! 2. **Welche `ApprovalPolicy`?** Wiederverwendet ausschließlich das Feld, das
//!    `Surface::ModelTool` bereits kennt — keine eigene Web-Autoritätsachse.
//!    Irreversible Aktionen (`stop`, `plan`, `goal`) bekommen `approval =
//!    "always"`, identisch zu ihrer ModelTool-Deklaration.
//! 3. **`PermissionTier` bleibt unverändert** — sie stammt vom erbauenden
//!    Knoten und wird nicht angehoben oder abgesenkt, nur weil eine weitere
//!    Fläche hinzukommt.
//! 4. **Ausschluss bei gemischtem Dispatch.** Operationen, deren Callback
//!    sowohl lesende als auch mutierende Sub-Kommandos über denselben
//!    Aufrufpfad bedient (`memory`, `context-proposal`, `agent`, `plugins`,
//!    `skills`) und die deshalb schon keine `ModelTool`-Fläche haben, bekommen
//!    aus demselben Grund auch keine Web-Fläche: weder ein pauschales
//!    `method: WebMethod::Get` (würde die mutierenden Sub-Kommandos falsch
//!    labeln) noch ein pauschales `approval` auf die lesenden Sub-Kommandos
//!    (unnötige Bestätigungspflicht) ist korrekt, ohne die Operation in
//!    getrennte Surfaces aufzuteilen — das liegt außerhalb dieses Knotens.
//! 5. **Ausschluss bei sitzungsgebundenen bzw. dateiändernden Operationen.**
//!    `new` und `compact` wirken auf die lebende TUI-Sitzung, `skills` und
//!    `plugins` lesen bzw. ändern Manifeste auf der Platte — beides hat
//!    (noch) keine sinnvolle, getrennte Web-Fläche.
//! 6. **Ausschluss bei Selbstautoritäts-Operationen.** `mode`, `model`,
//!    `provider` und `effort` verweigern bewusst schon die `ModelTool`-Fläche,
//!    weil das laufende Sprachmodell seine eigene Steuerung nicht selbst
//!    ändern darf; `mode` mutiert zusätzlich noch gar nichts (siehe dessen
//!    Moduldoku, `CONTROLLER_LACKS_MODE`). Für Web gilt dieselbe Vorsicht aus
//!    demselben Motiv wie Punkt 4 (gemischter Dispatch) plus der zusätzlichen
//!    Sorge, eine Wirkung vorzutäuschen, die es noch nicht gibt.
//!
//! Die vollständige Tabelle der exponierten und der bewusst nicht exponierten
//! Operationen mit Begründung steht im Abschlussbericht dieses Knotens; die
//! `#[operation(...)]`-Aufrufe der exponierten Operationen tragen je einen
//! Kommentar mit derselben Begründung direkt am `web(...)`-Unterattribut.
//!
//! # Nebenläufigkeit
//! Alle Op-Structs sind `Send + Sync`, weil das `#[operation]`-Makro Unit-Structs
//! ohne inneren Zustand erzeugt.

#![forbid(unsafe_code)]

pub mod add_workdir;
pub mod agent;
pub mod agents_graph;
pub mod analyze;
pub mod approval;
pub mod approve;
mod assistant;
pub mod attach;
pub mod budget;
pub mod bug_report;
pub mod cancel;
pub mod command_meta;
pub mod compact;
pub(crate) mod config_util;
pub mod context_proposal;
pub mod deny;
pub mod diary;
pub mod diff;
pub mod dod;
pub mod dod_assignment;
// PL-100 WP 1.9: `/dod model show|set|clear` (Subbefehl von `/dod`, nur für
// Menschen) und die Lokalitätsregel des Triage-Providers.
pub mod dod_model;
pub mod dream;
pub mod dream_run;
pub mod effort;
pub mod explore;
pub mod export;
// R18 (D-B, F1): `gateway.*` — Gateway-Inspektion/-Verwaltung über
// `Arc<dyn GatewayPort>` plus Diagnose ohne Port (`gateway.health`/`.logs`,
// `gateway.channels.*`).
// Nicht Teil von `register_all`: registrieren die Gateway-Contributors der
// Runtime, nur für die UIA.
pub mod gateway_ops;
pub mod goal;
pub mod help;
// Crypto-Infrastruktur H5: `infra.*` (Status, Health, AuthHub-Schlüssel).
// Nicht Teil von `register_all`: registriert nur der
// `InfrastructureContributor` der Runtime, wenn `[infrastructure]` gesetzt ist.
pub mod infra;
// Server-derived reach for durable job mutations (Slash vs model tool).
pub mod job_authority;
// H12: Mandanten-Sichtbarkeit durabler Jobs (gemeinsam für ps/work/attach/…).
pub mod image;
pub(crate) mod job_tenant;
pub mod jobs;
pub mod kanban;
pub mod knowledge_args;
pub mod knowledge_common;
#[cfg(test)]
pub(crate) mod knowledge_test_support;
pub mod learn;
// Live-Stand der aufgelösten Konfiguration (Spiegel gelungener Persistenz).
pub mod live_config;
// Live-Übernahme von Modellwechseln (Provider-Neubau, Rollenwahl).
pub mod learning_job;
pub mod live_model;
pub mod matrix;
pub mod memory;
pub mod memory_job;
pub mod mode;
pub mod model;
// Modelle und Zusammenstellungen planen und ändern. Bewusst keine Operation und
// nicht Teil von `register_all`: das Sprachmodell darf nichts davon aufrufen.
pub mod model_admin;
pub mod models;
// Runde 5, Teil G: `/models worker` — Modellwahl je UIA-Worker-Rolle.
pub(crate) mod models_workers;
pub mod new;
pub mod palace;
pub mod permissions;
pub mod plan;
// Runde 5, Teil P: Plan-Katalog, Bestätigung, Schritt-Verfolgung.
pub(crate) mod plan_catalog;
pub mod plugins;
pub(crate) mod project_memory;
mod projects;
pub mod provider;
pub mod ps;
pub mod quit;
pub mod research;
pub mod retention_job;
pub mod retry;
pub mod review;
pub mod sandbox_lease;
pub mod security;
pub mod settings;
// `setup.check` und `setup.propose`: nur lesen und vorschlagen. Nicht Teil von
// `register_all`, siehe Crate-Doku.
pub mod setup;
pub mod skills;
pub mod status;
pub mod stop;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
pub(crate) mod testutil;
pub mod tool_index_op;
pub mod usage;
// PL-90: `intent_cycle.*` (start/status/list/stop) und `/cycle` — dauerhafte,
// nur lesende Intent-Zyklen; registriert über `register_intent_cycle_tools`.
pub mod intent_cycle;
pub mod work;
pub mod work_result;
// R14: `work_driver.*` (enqueue/status/stop) — nur Tool- und Web-Flächen,
// registriert über `register_work_driver_tools` neben der Planungsfläche.
pub mod proactive;
pub mod work_driver;
pub mod workbench;

// `plan`, `apply` und `view` bleiben unter `model_admin::`, damit ihre Namen
// hier nicht mehrdeutig sind.
pub use model_admin::{
    Blocked, ChangePlan, ExactModelTest, ModelChange, ModelTestBackend, ModelUseSource, OwnValues,
    ProviderUses, ScanCoverage, SharedModelTestBackend, SharedModelUseSource, VisibilityRule,
};

use std::sync::Arc;

use harw_operations::Operation;
use harw_operations::registry::OperationRegistry;
use harw_plan::config::PlanToolConfig;

/// Declares one operation list: a private constructor `fn $ops()` returning
/// the operations as an array whose length is derived from the list itself,
/// plus the matching `const $count` (the number of listed operations).
///
/// There is no hand-maintained array length or count constant: adding or
/// removing a line changes both. The registering functions iterate
/// `$ops()` and return `$count`.
macro_rules! register_ops {
    (
        $(#[$meta:meta])*
        $vis:vis const $count:ident;
        fn $ops:ident = [ $($op:expr),+ $(,)? ];
    ) => {
        $(#[$meta])*
        $vis const $count: usize = [$(stringify!($op)),+].len();

        fn $ops() -> [Arc<dyn Operation>; $count] {
            [ $($op),+ ]
        }
    };
}

/// Registriert alle Kern-Operationen der Grundausstattung in der Registry.
///
/// # Beschreibung
/// Fügt der übergebenen [`OperationRegistry`] eine `Arc<dyn Operation>`-Instanz
/// jeder konkreten Op-Struct hinzu — jeweils genau einmal, in fester Reihenfolge:
/// `help, status, settings, proactive, quit, new, work, work.result, ps, attach, stop, diff,
/// agent, skills,
/// plugins, model, image.inspect, provider, uia-model, uia-provider, permissions, compact, budget,
/// memory, effort, mode, context-proposal, approval.pending, approval.resolve, agents.graph,
/// security.events.list, security.findings.list, security.freeze.list,
/// security.samples.list, security.verdicts.list,
/// add-workdir, export, usage, bug-report, approve, deny, review, cancel, retry,
/// provider-concurrency, uia-worker-model, uia-effort, sandbox-lease, models,
/// workbench, kanban, diary, palace, dream, learn, matrix, jobs, dod, dod.status,
/// dod.findings, dod.sensors, tool.index, tool.describe, tool.discover`.
///
/// Die Reihenfolge steuert nur die `iter()`-Reihenfolge und den Fallback-Namens-
/// Vorschlag; die eigentliche Auflösung erfolgt über `find_by_name` /
/// `find_by_command`.
///
/// # Argumente
/// - `registry` (`&mut OperationRegistry`): Ziel-Registry, die erweitert wird.
///   Bereits registrierte Operationen bleiben erhalten (kein Deduplizieren).
///
/// # Nebenläufigkeit
/// Erfordert `&mut`-Zugriff auf die Registry. Für parallele Aufbau-Szenarien
/// muss der Aufrufer synchronisieren (z. B. `OnceLock<Arc<OperationRegistry>>`).
///
/// # Beispiel
/// ```rust
/// use harw_operations::registry::OperationRegistry;
///
/// let mut registry = OperationRegistry::new();
/// harw_ops::register_all(&mut registry);
/// assert_eq!(registry.len(), 66);
/// assert!(registry.find_by_name("settings").is_some());
/// assert!(registry.find_by_name("proactive").is_some());
/// assert!(registry.find_by_name("tool.describe").is_some());
/// assert!(registry.find_by_name("tool.discover").is_some());
/// assert!(registry.find_by_command("/dod").is_some());
/// assert!(registry.find_by_name("dod.findings").is_some());
/// assert!(registry.find_by_name("tool.index").is_some());
/// assert!(registry.find_by_name("help").is_some());
/// assert!(registry.find_by_name("work.result").is_some());
/// assert!(registry.find_by_command("/uia-provider").is_some());
/// assert!(registry.find_by_command("/uia-model").is_some());
/// assert!(registry.find_by_command("/uia-worker-model").is_some());
/// assert!(registry.find_by_command("/uia-effort").is_some());
/// assert!(registry.find_by_command("/status").is_some());
/// assert!(registry.find_by_command("/effort").is_some());
/// assert!(registry.find_by_command("/mode").is_some());
/// assert!(registry.find_by_command("/context-proposal").is_some());
/// assert!(registry.find_by_name("approval.pending").is_some());
/// assert!(registry.find_by_name("approval.resolve").is_some());
/// assert!(registry.find_by_command("/add-workdir").is_some());
/// assert!(registry.find_by_command("/export").is_some());
/// assert!(registry.find_by_command("/usage").is_some());
/// assert!(registry.find_by_command("/bug-report").is_some());
/// assert!(registry.find_by_command("/approve").is_some());
/// assert!(registry.find_by_command("/deny").is_some());
/// assert!(registry.find_by_command("/review").is_some());
/// assert!(registry.find_by_command("/cancel").is_some());
/// assert!(registry.find_by_command("/retry").is_some());
/// assert!(registry.find_by_command("/sandbox-lease").is_some());
/// assert!(registry.find_by_command("/models").is_some());
/// assert!(registry.find_by_command("/workbench").is_some());
/// assert!(registry.find_by_command("/kanban").is_some());
/// assert!(registry.find_by_command("/diary").is_some());
/// assert!(registry.find_by_command("/palace").is_some());
/// assert!(registry.find_by_command("/dream").is_some());
/// ```
pub fn register_all(registry: &mut OperationRegistry) {
    let ops = base_ops();
    for op in ops {
        registry.register(op);
    }
}

register_ops! {
    /// Anzahl der Operationen der Grundausstattung ([`register_all`]).
    const BASE_OP_COUNT;
    fn base_ops = [

        Arc::new(help::HelpOperation),
        Arc::new(status::StatusOperation),
        Arc::new(settings::SettingsOperation),
        Arc::new(proactive::ProactiveOperation),
        Arc::new(quit::QuitOperation),
        Arc::new(new::NewOperation),
        Arc::new(work::WorkOperation),
        Arc::new(work_result::WorkResultOperation),
        Arc::new(ps::PsOperation),
        Arc::new(attach::AttachOperation),
        Arc::new(stop::StopOperation),
        Arc::new(diff::DiffOperation),
        Arc::new(agent::AgentOperation),
        Arc::new(skills::SkillsOperation),
        Arc::new(plugins::PluginsOperation),
        Arc::new(model::ModelOperation),
        Arc::new(image::ImageInspectOperation),
        Arc::new(provider::ProviderOperation),
        // UIA-specific pinned provider/model selection (`uia_provider`/
        // `uia_model`), independent of `default_provider`/`default_model` —
        // structural twins of `model`/`provider` above, registered next to
        // them for the same reason.
        Arc::new(model::UiaModelOperation),
        Arc::new(provider::UiaProviderOperation),
        Arc::new(permissions::PermissionsOperation),
        Arc::new(compact::CompactOperation),
        Arc::new(budget::BudgetOperation),
        Arc::new(memory::MemoryOperation),
        Arc::new(effort::EffortOperation),
        // `/mode` steuert die Session, nicht die Planungsfläche: es gehört zur
        // Grundausstattung und hängt bewusst *nicht* am `[tools.plan]`-Gate.
        // Ohne registrierten SessionController meldet es das ehrlich.
        Arc::new(mode::ModeOperation),
        // `/context-proposal` ist Operator-Governance auf Kontextprogramm-
        // Vorschlägen, kein Recherche-/Plan-Schritt: es gehört genau wie
        // `/mode` zur Grundausstattung und nicht hinter das `[tools.plan]`-
        // Gate (siehe Moduldoku, Abschnitt „Op-Set").
        Arc::new(context_proposal::ContextProposalOperation),
        // Bestätigungsfläche (UI-06-Folgeknoten): macht `harw_web::security`
        // über `Surface::Web` erreichbar, ohne selbst zu autorisieren (siehe
        // `approval`-Moduldoku). Grundausstattung statt Planungsfläche, aus
        // demselben Grund wie `mode`/`context-proposal` oben.
        Arc::new(approval::ApprovalPendingOperation),
        Arc::new(approval::ApprovalResolveOperation),
        Arc::new(agents_graph::AgentsGraphOperation),
        Arc::new(security::SecurityEventsListOperation),
        Arc::new(security::SecurityFindingsListOperation),
        Arc::new(security::SecurityFreezeListOperation),
        Arc::new(security::SecuritySamplesListOperation),
        Arc::new(security::SecurityVerdictsListOperation),
        Arc::new(assistant::AssistantClientOperation),
        Arc::new(projects::ProjectClientOperation),
        // Slice B4 (Contract §2 A8): Sitzungs-/Oberflächen-Steuerung wie
        // `mode`/`context-proposal` oben — Grundausstattung, nicht hinter
        // dem `[tools.plan]`-Gate.
        Arc::new(add_workdir::AddWorkdirOperation),
        Arc::new(export::ExportOperation),
        // `/usage` (Agent OPS): liest `SessionStateSnapshot::total_usage` über
        // `OpContextCoreExt::state_store()` — reine Session-Introspektion wie
        // `mode`/`context-proposal` oben, deshalb Grundausstattung statt
        // Planungsfläche.
        Arc::new(usage::UsageOperation),
        // Manueller lokaler Bug-Report-Fallback (siehe `crate::bug_report`-
        // Moduldoku): reine Session-/Diagnose-Fläche wie `usage` oben,
        // deshalb Grundausstattung statt Planungsfläche.
        Arc::new(bug_report::BugReportOperation),
        // Genehmigungs-Befehlsgruppe (Interaktionsvertrag §2.3/§4): siehe
        // Moduldoku, Abschnitt „Op-Set", und die jeweiligen Modul-Dokus für
        // Umfang und bekannte Lücken gegenüber dem Vertrag.
        Arc::new(approve::ApproveOperation),
        Arc::new(deny::DenyOperation),
        Arc::new(review::ReviewOperation),
        Arc::new(cancel::CancelOperation),
        Arc::new(retry::RetryOperation),
        // W6b — UIA-Sichtbarkeit auf Provider-Concurrency/Rate-Limit-Zustand +
        // Live-Anpassung (siehe `crate::provider`-Moduldoku): eigene Operation
        // statt Unterbefehl von `/provider`, weil `/provider` bewusst KEIN
        // `model_tool` trägt ("Provider switches are exclusively permitted as
        // operator commands") — die Concurrency-Anpassung dagegen MUSS auch
        // der UIA selbst zugänglich sein (Reaktion auf beobachtete 429).
        Arc::new(provider::ProviderConcurrencyOperation),
        // Structural twin of `uia-model`/`uia-provider` above: pins
        // `uia_worker_model` (independent of `default_model`/`uia_model`),
        // effective from the next UIA-worker session. Was implemented but
        // never registered until this node, so `/uia-worker-model` —
        // including the TUI picker's `switch <id>` follow-up — ran into an
        // unknown command.
        Arc::new(model::UiaWorkerModelOperation),
        // Structural twin of `uia-model`/`uia-worker-model` above: pins
        // `uia_effort`, independent of the session's default reasoning
        // effort. Same registration gap and fix as `uia-worker-model`.
        Arc::new(effort::UiaEffortOperation),
        // Der einzige Weg, über
        // den ein Modell selbst eine Host-Freigabe für `shell.exec`
        // anfordern kann (siehe Moduldoku, Abschnitt „Op-Set", und
        // `crate::sandbox_lease`-Moduldoku).
        Arc::new(sandbox_lease::SandboxLeaseOperation),
        // `/models`: rollenbezogene Modellwahl (UIA, Worker, Orchestrator,
        // interne Stellen) — Katalog-/Konfigurationsfläche wie `model` oben,
        // Grundausstattung statt Planungsfläche.
        Arc::new(models::ModelsOperation),
        // Wissensfläche (`workbench`, `kanban`, `diary`, `palace`, `dream`): Operator-
        // Befehle auf dem Knowledge-Store der Session, unabhängig vom
        // `[tools.plan]`-Gate.
        Arc::new(workbench::WorkbenchOperation),
        Arc::new(kanban::KanbanOperation),
        Arc::new(diary::DiaryOperation),
        Arc::new(palace::PalaceOperation),
        Arc::new(dream::DreamOperation),
        Arc::new(learn::LearnOperation),
        Arc::new(matrix::MatrixOperation),
        // Plan R9, Teil F: Hintergrund-Jobs der Sitzung (`/jobs`, nur TUI,
        // handelt als Bedienerin; kein Modell-Werkzeug).
        Arc::new(jobs::JobsOperation),
        // PL-97 D3: Harw-DoD — `/dod` (Operator, Kanäle nur lesende
        // Unterbefehle) und die drei lesenden Modell-Werkzeuge ohne Freigabe.
        // Kein Gate: ohne installierte Suite melden sie das ehrlich.
        Arc::new(dod::DodCommandOperation),
        Arc::new(dod::DodStatusOperation),
        Arc::new(dod::DodFindingsOperation),
        Arc::new(dod::DodSensorsOperation),
        // PL-97 B2: der lesende Werkzeug-Index für das Modell (ohne Freigabe,
        // ohne Sandbox-Recht; statische Daten dieses Binaries).
        Arc::new(tool_index_op::ToolIndexOperation),
        Arc::new(tool_index_op::ToolDescribeOperation),
        Arc::new(tool_index_op::ToolDiscoverOperation),
    ];
}

/// Registriert die Planungs-, Explorations- und Recherche-Operationen — gegated.
///
/// # Beschreibung
/// Fügt der Registry sieben Operationen hinzu: `plan`, `goal`, `explore`,
/// `research`, `research_deps`, `research_web` und `analyze`. Ist
/// `config.enabled` `false`, wird **nichts** registriert und die Funktion ist
/// ein No-op.
///
/// Das Gate wirkt damit *vor* dem Modell: eine nicht registrierte Operation
/// erscheint gar nicht erst in der Werkzeugliste eines `ModelRequest`. Das ist
/// strukturell stärker als eine Laufzeitprüfung im Op-Rumpf — es gibt keine
/// Aufrufmöglichkeit, statt einen abgelehnten Aufruf. Die Operationen prüfen
/// `enabled` **zusätzlich** in ihrem Rumpf (fail-closed, defense in depth), für
/// den Fall, dass eine Laufzeit sie an diesem Gate vorbei registriert.
///
/// Die sieben Operationen stehen bewusst zusammen: `explore`, `research` und
/// `research_*` erzeugen die Findings, die `plan reconcile` zu Evidenz macht, und `analyze`
/// schreibt seine Ergebnisse in denselben Plan. Ohne Plan-Store wäre die
/// Recherche folgenlos — sie zusammen zu schalten hält den Kreis geschlossen.
///
/// # Argumente
/// - `registry` (`&mut OperationRegistry`): Ziel-Registry, die erweitert wird.
/// - `config` (`&PlanToolConfig`): Gate; nur `enabled` wird hier gelesen. Die
///   übrigen Felder (`require_exploration_for`, `exploration_ttl_secs`,
///   `max_expand_depth`) wertet der Plan-Store bei der Validierung aus.
///
/// # Rückgabe
/// Die Anzahl tatsächlich registrierter Operationen: [`PLAN_TOOL_COUNT`] oder `0`.
///
/// # Nebenläufigkeit
/// Erfordert `&mut`-Zugriff auf die Registry; der Aufrufer synchronisiert.
///
/// # Beispiel
/// ```rust
/// use harw_operations::registry::OperationRegistry;
/// use harw_plan::config::PlanToolConfig;
///
/// let mut registry = OperationRegistry::new();
/// harw_ops::register_all(&mut registry);
///
/// // Ausgeschaltet: nichts kommt hinzu.
/// let added = harw_ops::register_plan_tools(&mut registry, &PlanToolConfig::default());
/// assert_eq!(added, 0);
/// assert!(registry.find_by_command("/plan").is_none());
///
/// // Eingeschaltet: die Planungsfläche erscheint.
/// let enabled = PlanToolConfig::enabled_defaults();
/// let added = harw_ops::register_plan_tools(&mut registry, &enabled);
/// assert_eq!(added, harw_ops::PLAN_TOOL_COUNT);
/// assert!(registry.find_by_command("/plan").is_some());
/// assert!(registry.find_by_command("/goal").is_some());
/// assert!(registry.find_by_command("/research").is_some());
/// assert!(registry.find_by_command("/analyze").is_some());
/// ```
pub fn register_plan_tools(registry: &mut OperationRegistry, config: &PlanToolConfig) -> usize {
    if !config.enabled {
        return 0;
    }
    let ops = plan_ops();
    for op in ops {
        registry.register(op);
    }
    PLAN_TOOL_COUNT
}

register_ops! {
    /// Anzahl der Operationen, die [`register_plan_tools`] bei aktivem Gate hinzufügt.
    pub const PLAN_TOOL_COUNT;
    fn plan_ops = [

        Arc::new(plan::PlanOperation),
        Arc::new(goal::GoalOperation),
        Arc::new(explore::ExploreOperation),
        Arc::new(research::ResearchOperation),
        Arc::new(research::ResearchDepsOperation),
        Arc::new(research::ResearchWebOperation),
        Arc::new(analyze::AnalyzeOperation),
    ];
}

/// Registriert die WorkDriver-Operationen — hinter demselben Gate wie die
/// Planungsfläche.
///
/// # Beschreibung
/// Fügt `work_driver.enqueue`, `work_driver.status` und `work_driver.stop`
/// hinzu (siehe [`work_driver`]-Moduldoku). Sie hängen am Goal-Store der
/// Planungsfläche und stehen deshalb hinter `[tools.plan] enabled`; ist das
/// Gate zu, wird nichts registriert.
///
/// Bewusst **nicht** Teil von [`register_plan_tools`]: keine der drei trägt
/// eine Command-Fläche, und `work_driver.enqueue` ist zur Laufzeit nur für
/// Orchestratoren nutzbar, deren IR einen `[work_driver]`-Abschnitt hat (die
/// Runtime legt dafür `Arc<work_driver::WorkDriverCaller>` in den
/// `OpContext`). Die Runtime ruft diese Funktion direkt nach
/// [`register_plan_tools`] auf.
///
/// # Rückgabe
/// [`WORK_DRIVER_TOOL_COUNT`] oder `0`.
///
/// # Nebenläufigkeit
/// Erfordert `&mut`-Zugriff auf die Registry; der Aufrufer synchronisiert.
///
/// # Beispiel
/// ```rust
/// use harw_operations::registry::OperationRegistry;
/// use harw_plan::config::PlanToolConfig;
///
/// let mut registry = OperationRegistry::new();
/// assert_eq!(
///     harw_ops::register_work_driver_tools(&mut registry, &PlanToolConfig::default()),
///     0
/// );
/// let added = harw_ops::register_work_driver_tools(
///     &mut registry,
///     &PlanToolConfig::enabled_defaults(),
/// );
/// assert_eq!(added, harw_ops::WORK_DRIVER_TOOL_COUNT);
/// assert!(registry.find_by_name("work_driver.enqueue").is_some());
/// assert!(registry.find_by_name("work_driver.status").is_some());
/// assert!(registry.find_by_name("work_driver.stop").is_some());
/// ```
pub fn register_work_driver_tools(
    registry: &mut OperationRegistry,
    config: &PlanToolConfig,
) -> usize {
    if !config.enabled {
        return 0;
    }
    let ops = work_driver_ops();
    for op in ops {
        registry.register(op);
    }
    WORK_DRIVER_TOOL_COUNT
}

register_ops! {
    /// Anzahl der Operationen, die [`register_work_driver_tools`] bei aktivem Gate hinzufügt.
    pub const WORK_DRIVER_TOOL_COUNT;
    fn work_driver_ops = [

        Arc::new(work_driver::WorkDriverEnqueueOperation),
        Arc::new(work_driver::WorkDriverStatusOperation),
        Arc::new(work_driver::WorkDriverStopOperation),
    ];
}

/// Registriert die Intent-Zyklus-Operationen (PL-90) — hinter demselben
/// Gate wie die Planungsfläche.
///
/// # Beschreibung
/// Fügt `intent_cycle.start`, `intent_cycle.status`, `intent_cycle.list`,
/// `intent_cycle.stop` und die Befehls-Operation `intent_cycle` (`/cycle`)
/// hinzu (siehe [`intent_cycle`]-Moduldoku). Ist `[tools.plan] enabled` aus,
/// wird nichts registriert. Die Runtime ruft diese Funktion direkt nach
/// [`register_work_driver_tools`] auf.
///
/// # Rückgabe
/// [`INTENT_CYCLE_TOOL_COUNT`] oder `0`.
///
/// # Beispiel
/// ```rust
/// use harw_operations::registry::OperationRegistry;
/// use harw_plan::config::PlanToolConfig;
///
/// let mut registry = OperationRegistry::new();
/// assert_eq!(
///     harw_ops::register_intent_cycle_tools(&mut registry, &PlanToolConfig::default()),
///     0
/// );
/// let added = harw_ops::register_intent_cycle_tools(
///     &mut registry,
///     &PlanToolConfig::enabled_defaults(),
/// );
/// assert_eq!(added, harw_ops::INTENT_CYCLE_TOOL_COUNT);
/// assert!(registry.find_by_name("intent_cycle.start").is_some());
/// ```
pub fn register_intent_cycle_tools(
    registry: &mut OperationRegistry,
    config: &PlanToolConfig,
) -> usize {
    if !config.enabled {
        return 0;
    }
    for op in intent_cycle_ops() {
        registry.register(op);
    }
    INTENT_CYCLE_TOOL_COUNT
}

register_ops! {
    /// Anzahl der Operationen, die [`register_intent_cycle_tools`] bei aktivem Gate hinzufügt
    /// (fünf: `intent_cycle.start`/`.status`/`.list`/`.stop` und `intent_cycle` für `/cycle`).
    pub const INTENT_CYCLE_TOOL_COUNT;
    fn intent_cycle_ops = [
        Arc::new(intent_cycle::IntentCycleStartOperation),
        Arc::new(intent_cycle::IntentCycleStatusOperation),
        Arc::new(intent_cycle::IntentCycleListOperation),
        Arc::new(intent_cycle::IntentCycleStopOperation),
        Arc::new(intent_cycle::IntentCycleCommandOperation),
    ];
}

#[cfg(test)]
mod tests {
    use super::register_all;
    use crate::test_support::{TestError, TestResult};
    use harw_operations::operation::WebMethod;
    use harw_operations::registry::OperationRegistry;
    use harw_operations::{ApprovalPolicy, PermissionTier, Surface};
    use harw_plan::config::PlanToolConfig;

    /// Baut eine Registry mit allen Operationen inklusive der gegateten
    /// Planungsfläche — die Ausgangslage für alle `Surface::Web`-Tests unten.
    fn full_registry() -> OperationRegistry {
        let mut reg = OperationRegistry::new();
        register_all(&mut reg);
        super::register_plan_tools(&mut reg, &PlanToolConfig::enabled_defaults());
        super::register_work_driver_tools(&mut reg, &PlanToolConfig::enabled_defaults());
        super::register_intent_cycle_tools(&mut reg, &PlanToolConfig::enabled_defaults());
        reg
    }

    /// Erwartete `Surface::Web`-Deklaration: Operationsname, Pfad, `method`
    /// und `approval`. Die genehmigende Begründung für jede Zeile steht am
    /// jeweiligen `#[operation(...)]`-Aufruf in der Op-Datei (siehe dort).
    const EXPECTED_WEB_SURFACES: &[(&str, &str, WebMethod, ApprovalPolicy)] = &[
        (
            "assistant.client",
            "/api/assistant",
            WebMethod::Post,
            ApprovalPolicy::None,
        ),
        (
            "project.client",
            "/api/projects",
            WebMethod::Post,
            ApprovalPolicy::None,
        ),
        ("help", "/api/help", WebMethod::Get, ApprovalPolicy::None),
        (
            "status",
            "/api/status",
            WebMethod::Get,
            ApprovalPolicy::None,
        ),
        ("ps", "/api/ps", WebMethod::Get, ApprovalPolicy::None),
        ("diff", "/api/diff", WebMethod::Get, ApprovalPolicy::None),
        ("work", "/api/work", WebMethod::Get, ApprovalPolicy::None),
        (
            "attach",
            "/api/attach",
            WebMethod::Get,
            ApprovalPolicy::None,
        ),
        (
            "permissions",
            "/api/permissions",
            WebMethod::Post,
            ApprovalPolicy::Always,
        ),
        (
            "explore",
            "/api/explore",
            WebMethod::Get,
            ApprovalPolicy::None,
        ),
        (
            "research",
            "/api/research",
            WebMethod::Get,
            ApprovalPolicy::None,
        ),
        (
            "research_deps",
            "/api/research-deps",
            WebMethod::Get,
            ApprovalPolicy::None,
        ),
        (
            "research_web",
            "/api/research-web",
            WebMethod::Get,
            ApprovalPolicy::None,
        ),
        // `analyze` deklarierte vor W3-M `readonly`, obwohl sein Rumpf dauerhaft
        // in den Plan-Store schreibt und einen Fan-out startet (F-031,
        // Register `x-findings-register-w1-w3.md:359`). Agent OPS-1 hat das in
        // seinem Owned-File `harw-ops/src/analyze.rs` bereits auf
        // `method = "post"` korrigiert (siehe `ledger/W3M/OPS-1.md` §3.1) —
        // diese Tabelle folgt dem tatsächlichen, korrigierten Code, nicht der
        // alten (falschen) `readonly`-Deklaration.
        (
            "analyze",
            "/api/analyze",
            WebMethod::Post,
            ApprovalPolicy::None,
        ),
        ("stop", "/api/stop", WebMethod::Post, ApprovalPolicy::Always),
        ("plan", "/api/plan", WebMethod::Post, ApprovalPolicy::Always),
        ("goal", "/api/goal", WebMethod::Post, ApprovalPolicy::Always),
        (
            "approval.pending",
            "/api/approval-pending",
            WebMethod::Get,
            ApprovalPolicy::None,
        ),
        (
            "approval.resolve",
            "/api/approval-resolve",
            WebMethod::Post,
            ApprovalPolicy::None,
        ),
        (
            "agents.graph",
            "/api/agents/graph",
            WebMethod::Post,
            ApprovalPolicy::None,
        ),
        (
            "security.events.list",
            "/api/security/events",
            WebMethod::Get,
            ApprovalPolicy::None,
        ),
        (
            "security.findings.list",
            "/api/security/findings",
            WebMethod::Get,
            ApprovalPolicy::None,
        ),
        (
            "security.freeze.list",
            "/api/security/freeze",
            WebMethod::Get,
            ApprovalPolicy::None,
        ),
        (
            "security.samples.list",
            "/api/security/samples",
            WebMethod::Get,
            ApprovalPolicy::None,
        ),
        (
            "security.verdicts.list",
            "/api/security/verdicts",
            WebMethod::Get,
            ApprovalPolicy::None,
        ),
        (
            "work_driver.enqueue",
            "/api/work-driver/enqueue",
            WebMethod::Post,
            ApprovalPolicy::Always,
        ),
        (
            "work_driver.status",
            "/api/work-driver/status",
            WebMethod::Get,
            ApprovalPolicy::None,
        ),
        (
            "work_driver.stop",
            "/api/work-driver/stop",
            WebMethod::Post,
            ApprovalPolicy::Always,
        ),
        (
            "intent_cycle.start",
            "/api/intent-cycle/start",
            WebMethod::Post,
            ApprovalPolicy::Always,
        ),
        (
            "intent_cycle.status",
            "/api/intent-cycle/status",
            WebMethod::Get,
            ApprovalPolicy::None,
        ),
        (
            "intent_cycle.list",
            "/api/intent-cycle/list",
            WebMethod::Get,
            ApprovalPolicy::None,
        ),
        (
            "intent_cycle.stop",
            "/api/intent-cycle/stop",
            WebMethod::Post,
            ApprovalPolicy::Always,
        ),
    ];

    #[test]
    fn every_exposed_operation_appears_with_its_web_path_in_the_registry() -> TestResult {
        // Der Prüfstein dieses Knotens: `Surface::Web` existierte seit UI-00,
        // aber keine reale Operation deklarierte ihn — der Typgenerator für
        // `webui/lib/generated/operations.ts` sah `[] as const`. Dieser Test
        // belegt, dass jede hier als exponiert entschiedene Operation jetzt
        // tatsächlich über die Registry mit ihrem Web-Pfad auffindbar ist.
        let reg = full_registry();
        for (name, path, method, approval) in EXPECTED_WEB_SURFACES {
            let op = reg.find_by_name(name.trim()).ok_or_else(|| {
                TestError::Unexpected(format!("operation '{name}' must be registered"))
            })?;
            let mut found = false;
            for surface in &op.meta().surfaces {
                if let Surface::Web {
                    path: p,
                    method: m,
                    approval: a,
                } = surface
                    && *p == *path
                    && *m == *method
                    && *a == *approval
                {
                    found = true;
                }
            }
            assert!(
                found,
                "operation '{name}' must declare Surface::Web {{ path: \"{path}\", method: {method:?}, approval: {approval:?} }}"
            );
        }
        Ok(())
    }

    #[test]
    fn web_surfaces_use_get_only_for_operations_that_do_not_mutate() {
        // Die Gegenprobe zur obigen Tabelle: alle als `WebMethod::Get`
        // deklarierten Web-Flächen gehören zu Operationen, die laut ihrer
        // eigenen Moduldoku nichts verändern (reine Auflistungen/Ansichten/
        // read-only-Kindagenten); die mutierenden Operationen (`stop`, `plan`,
        // `goal`, `approval.resolve`, `permissions`, `analyze`) stehen bewusst
        // mit `WebMethod::Post` in der Tabelle. `permissions` ist seit der
        // Umschaltung des Freigabemodus (`/permissions set`) darunter;
        // `analyze` seit dem F-031-Sicherheitsfix (siehe Kommentar an der
        // Tabellenzeile oben) — es persistiert dauerhaft im Plan-Store und
        // startet einen Fan-out, trotz vormals falsch deklariertem `readonly`.
        for (name, _path, method, _approval) in EXPECTED_WEB_SURFACES {
            let is_mutating = matches!(
                *name,
                "stop"
                    | "plan"
                    | "goal"
                    | "approval.resolve"
                    // `agents.graph` ändert nichts, braucht aber die Kennung des Chats im
                    // Rumpf. Der Web-Server reicht keine Query-Parameter durch.
                    | "agents.graph"
                    | "assistant.client"
                    | "project.client"
                    | "permissions"
                    | "analyze"
                    | "work_driver.enqueue"
                    | "work_driver.stop"
                    | "intent_cycle.start"
                    | "intent_cycle.stop"
            );
            let expected = if is_mutating {
                WebMethod::Post
            } else {
                WebMethod::Get
            };
            assert_eq!(
                *method, expected,
                "operation '{name}': web method must match its actual mutation behaviour"
            );
        }
    }

    #[test]
    fn web_surfaces_carry_the_same_permission_tier_as_the_operation() -> TestResult {
        // "Die PermissionTier bleibt unverändert" — jede Web-Fläche teilt sich
        // ein einziges `OperationMeta` mit den übrigen Flächen derselben
        // Operation, es gibt keinen zweiten, laxeren Berechtigungspfad.
        let reg = full_registry();
        let expected_permissions: &[(&str, PermissionTier)] = &[
            ("help", PermissionTier::Observer),
            ("status", PermissionTier::Observer),
            ("ps", PermissionTier::Observer),
            ("diff", PermissionTier::Observer),
            ("work", PermissionTier::Observer),
            ("attach", PermissionTier::Operator),
            ("permissions", PermissionTier::Operator),
            ("explore", PermissionTier::Operator),
            ("research", PermissionTier::Operator),
            ("research_deps", PermissionTier::Operator),
            ("research_web", PermissionTier::Operator),
            ("analyze", PermissionTier::Operator),
            ("stop", PermissionTier::Operator),
            ("plan", PermissionTier::Operator),
            ("goal", PermissionTier::Operator),
            ("approval.pending", PermissionTier::Observer),
            ("approval.resolve", PermissionTier::Operator),
            ("agents.graph", PermissionTier::Observer),
            ("security.events.list", PermissionTier::Operator),
            ("security.findings.list", PermissionTier::Operator),
            ("security.freeze.list", PermissionTier::Operator),
            ("security.samples.list", PermissionTier::Operator),
            ("security.verdicts.list", PermissionTier::Operator),
            ("assistant.client", PermissionTier::Operator),
            ("project.client", PermissionTier::Owner),
            ("work_driver.enqueue", PermissionTier::Operator),
            ("work_driver.status", PermissionTier::Observer),
            ("work_driver.stop", PermissionTier::Operator),
            ("intent_cycle.start", PermissionTier::Operator),
            ("intent_cycle.status", PermissionTier::Observer),
            ("intent_cycle.list", PermissionTier::Observer),
            ("intent_cycle.stop", PermissionTier::Operator),
            // Reine Befehls-Operation (`/cycle`): ohne Web-Fläche, daher nur hier.
            ("intent_cycle", PermissionTier::Operator),
        ];
        for (name, tier) in expected_permissions {
            let op = reg.find_by_name(name.trim()).ok_or_else(|| {
                TestError::Unexpected(format!("operation '{name}' must be registered"))
            })?;
            assert_eq!(
                op.meta().permission,
                *tier,
                "operation '{name}' permission tier must arrive unchanged"
            );
        }
        Ok(())
    }

    #[test]
    fn no_two_web_surfaces_share_a_path_and_registration_does_not_panic() {
        // `register_all`/`register_plan_tools` rufen intern `register()` auf,
        // das bei einer `RegistryError::WebPathCollision` panikt (siehe
        // `harw_operations::registry`). Dass dieser Test überhaupt zu Ende
        // läuft, ist bereits der Beweis, dass keine zwei der hier deklarierten
        // Operationen denselben `/api/...`-Pfad beanspruchen. Zusätzlich eine
        // explizite Eindeutigkeitsprüfung über alle registrierten Web-Pfade.
        let reg = full_registry();
        let mut seen = std::collections::BTreeSet::new();
        for op in reg.iter() {
            for surface in &op.meta().surfaces {
                if let Surface::Web { path, .. } = surface {
                    assert!(
                        seen.insert(*path),
                        "web path '{path}' is declared by more than one operation"
                    );
                }
            }
        }
        assert_eq!(seen.len(), EXPECTED_WEB_SURFACES.len());
    }

    #[test]
    fn negative_model_tool_checks_are_unaffected_by_web_exposure() -> TestResult {
        // Die bestehenden Negativprüfungen (welche Operation KEINE
        // ModelTool-Fläche hat) leben in den jeweiligen Op-Dateien
        // (`mode.rs`, `context_proposal.rs`, `memory.rs`, `plugins.rs`,
        // `skills.rs`) und wurden von diesem Knoten nicht angefasst — dieser
        // Test dokumentiert nur, dass keine dieser Operationen versehentlich
        // eine Web-Fläche bekommen hat, die dieselbe Ausnahme unterlaufen
        // würde.
        let reg = full_registry();
        for name in ["mode", "context-proposal", "memory", "plugins", "skills"] {
            let op = reg.find_by_name(name).ok_or_else(|| {
                TestError::Unexpected(format!("operation '{name}' must be registered"))
            })?;
            assert!(
                !op.meta()
                    .surfaces
                    .iter()
                    .any(|s| matches!(s, Surface::Web { .. })),
                "operation '{name}' must not have gained a Web surface"
            );
        }
        Ok(())
    }

    #[test]
    fn register_all_adds_the_complete_base_inventory() {
        let mut reg = OperationRegistry::new();
        register_all(&mut reg);
        assert_eq!(reg.len(), super::BASE_OP_COUNT);
        assert_eq!(reg.len(), 66);
        for name in [
            "settings",
            "proactive",
            "tool.index",
            "tool.describe",
            "tool.discover",
        ] {
            assert!(
                reg.find_by_name(name).is_some(),
                "missing base operation {name}"
            );
        }
    }

    #[test]
    fn register_plan_tools_is_a_no_op_while_the_gate_is_closed() {
        let mut reg = OperationRegistry::new();
        register_all(&mut reg);
        let before = reg.len();

        let added = super::register_plan_tools(&mut reg, &PlanToolConfig::default());

        assert_eq!(added, 0, "geschlossenes Gate darf nichts registrieren");
        assert_eq!(reg.len(), before, "Registry darf nicht wachsen");
        for path in ["/plan", "/goal", "/explore", "/research", "/analyze"] {
            assert!(
                reg.find_by_command(path).is_none(),
                "{path} darf bei geschlossenem Gate nicht auffindbar sein",
            );
        }
    }

    #[test]
    fn register_plan_tools_adds_the_planning_surface_when_enabled() {
        let mut reg = OperationRegistry::new();
        register_all(&mut reg);
        let before = reg.len();

        let added = super::register_plan_tools(&mut reg, &PlanToolConfig::enabled_defaults());

        assert_eq!(added, super::PLAN_TOOL_COUNT);
        assert_eq!(reg.len(), before + super::PLAN_TOOL_COUNT);
        for path in [
            "/plan",
            "/goal",
            "/explore",
            "/research",
            "/research-deps",
            "/research-web",
            "/analyze",
        ] {
            assert!(
                reg.find_by_command(path).is_some(),
                "{path} wurde nicht registriert",
            );
        }
    }

    #[test]
    fn register_work_driver_tools_follows_the_plan_gate() {
        let mut reg = OperationRegistry::new();
        register_all(&mut reg);
        let before = reg.len();

        let closed = super::register_work_driver_tools(&mut reg, &PlanToolConfig::default());
        assert_eq!(closed, 0, "geschlossenes Gate darf nichts registrieren");
        assert_eq!(reg.len(), before);

        let added =
            super::register_work_driver_tools(&mut reg, &PlanToolConfig::enabled_defaults());
        assert_eq!(added, super::WORK_DRIVER_TOOL_COUNT);
        assert_eq!(reg.len(), before + super::WORK_DRIVER_TOOL_COUNT);
        for name in [
            "work_driver.enqueue",
            "work_driver.status",
            "work_driver.stop",
        ] {
            let op = reg.find_by_name(name);
            assert!(op.is_some(), "{name} wurde nicht registriert");
            assert!(
                op.is_some_and(|op| !op
                    .meta()
                    .surfaces
                    .iter()
                    .any(|surface| matches!(surface, Surface::Command { .. }))),
                "{name} darf keine Command-Fläche tragen (kein TUI-Befehl)"
            );
        }
    }

    #[test]
    fn register_intent_cycle_tools_follows_the_plan_gate_and_only_the_cycle_op_has_a_command() {
        let mut reg = OperationRegistry::new();
        register_all(&mut reg);
        let before = reg.len();

        let closed = super::register_intent_cycle_tools(&mut reg, &PlanToolConfig::default());
        assert_eq!(closed, 0, "geschlossenes Gate darf nichts registrieren");
        assert_eq!(reg.len(), before);
        assert!(
            reg.find_by_command("/cycle").is_none(),
            "/cycle darf bei geschlossenem Gate nicht auffindbar sein"
        );

        let added =
            super::register_intent_cycle_tools(&mut reg, &PlanToolConfig::enabled_defaults());
        assert_eq!(added, super::INTENT_CYCLE_TOOL_COUNT);
        assert_eq!(super::INTENT_CYCLE_TOOL_COUNT, 5);
        assert_eq!(reg.len(), before + super::INTENT_CYCLE_TOOL_COUNT);

        // `/cycle` löst auf die Befehls-Operation `intent_cycle` auf ...
        assert_eq!(
            reg.find_by_command("/cycle").map(|op| op.meta().name),
            Some("intent_cycle")
        );
        // ... die übrigen vier Zyklus-Operationen tragen keine Befehlsfläche ...
        for name in [
            "intent_cycle.start",
            "intent_cycle.status",
            "intent_cycle.list",
            "intent_cycle.stop",
        ] {
            let op = reg.find_by_name(name);
            assert!(op.is_some(), "{name} wurde nicht registriert");
            assert!(
                op.is_some_and(|op| !op
                    .meta()
                    .surfaces
                    .iter()
                    .any(|surface| matches!(surface, Surface::Command { .. }))),
                "{name} darf keine Command-Fläche tragen"
            );
        }
        // ... und die Befehls-Operation ist für das Modell unerreichbar: nur
        // Befehlsfläche, kein Modell-Tool, keine Web-Route.
        let command = reg.find_by_name("intent_cycle");
        assert!(
            command.is_some_and(|op| op
                .meta()
                .surfaces
                .iter()
                .all(|surface| matches!(surface, Surface::Command { .. }))),
            "intent_cycle darf nur eine Command-Fläche tragen"
        );
    }

    #[test]
    fn mode_is_registered_unconditionally_not_behind_the_plan_gate() {
        // `/mode` steuert die Session, nicht die Planungsfläche. Läge es hinter
        // dem Gate, könnte eine Laufzeit ohne Plan-Store den Modus nicht mehr
        // wechseln — inklusive des Wechsels zurück nach `work`.
        let mut reg = OperationRegistry::new();
        register_all(&mut reg);
        assert!(reg.find_by_command("/mode").is_some());
    }

    #[test]
    fn register_all_registers_by_command_path() {
        let mut reg = OperationRegistry::new();
        register_all(&mut reg);
        for path in [
            "/help",
            "/status",
            "/quit",
            "/new",
            "/work",
            "/ps",
            "/attach",
            "/stop",
            "/diff",
            "/agent",
            "/skills",
            "/plugins",
            "/model",
            "/provider",
            "/permissions",
            "/compact",
            "/budget",
            "/effort",
            "/uia-worker-model",
            "/uia-effort",
            "/mode",
            "/context-proposal",
            "/add-workdir",
            "/export",
            "/usage",
            "/approve",
            "/deny",
            "/review",
            "/cancel",
            "/retry",
            "/sandbox-lease",
            "/models",
            "/workbench",
            "/kanban",
            "/diary",
            "/palace",
            "/dream",
            "/learn",
            "/matrix",
            "/dod",
        ] {
            assert!(
                reg.find_by_command(path).is_some(),
                "path {path} was not registered",
            );
        }
    }

    #[test]
    fn context_proposal_is_discoverable_through_the_registry_with_its_permission_intact()
    -> TestResult {
        // Der eigentliche Prüfstein dieses Integrationsschritts: die Operation
        // war fertig und getestet, aber in keiner Registry erreichbar (siehe
        // Moduldoku, Abschnitt „Op-Set" vor diesem Commit). Jetzt muss sie
        // über `/context-proposal` auffindbar sein, und ihre vom erbauenden
        // Knoten (AW5-09) festgelegte `PermissionTier` darf sich dabei nicht
        // verschoben haben.
        let mut reg = OperationRegistry::new();
        register_all(&mut reg);

        let op = reg
            .find_by_command("/context-proposal")
            .ok_or(TestError::Missing("/context-proposal must be registered"))?;
        assert_eq!(op.meta().name, "context-proposal");
        assert_eq!(
            op.meta().permission,
            harw_operations::PermissionTier::Operator,
            "permission tier must arrive unchanged from the building node"
        );
        Ok(())
    }

    #[test]
    fn every_declared_operation_struct_is_registered_somewhere() {
        // Vollständigkeitsprüfung: jede in dieser Crate deklarierte Operation
        // (per `#[operation(...)]`-Makro erzeugte `*Operation`-Struct) muss in
        // `register_all` oder `register_plan_tools` landen — sonst ist sie
        // gebaut, getestet, dokumentiert und für niemanden erreichbar. Genau
        // dieses Muster (`/context-proposal`) hat diesen Knoten ausgelöst; ein
        // Test wie dieser existierte vorher nicht, weil `register_all` bislang
        // nur seine eigene feste Liste gegen sich selbst prüfte (`len() == N`),
        // nie gegen die Menge aller im Crate deklarierten Operationen.
        let mut reg = OperationRegistry::new();
        register_all(&mut reg);
        super::register_plan_tools(&mut reg, &PlanToolConfig::enabled_defaults());
        super::register_work_driver_tools(&mut reg, &PlanToolConfig::enabled_defaults());
        super::register_intent_cycle_tools(&mut reg, &PlanToolConfig::enabled_defaults());

        let registered_names: std::collections::BTreeSet<&str> =
            reg.iter().map(|op| op.meta().name).collect();

        let declared_names = [
            "help",
            "status",
            "quit",
            "new",
            "work",
            "work.result",
            "ps",
            "attach",
            "stop",
            "diff",
            "agent",
            "skills",
            "plugins",
            "model",
            "provider",
            // `uia-model`/`uia-provider` were previously absent from this
            // completeness list although they were already registered in
            // `register_all` — an unexplained gap, not a deliberate
            // exception like `compact` below. Added here for the same
            // reason `uia-worker-model`/`uia-effort` triggered this node:
            // this list is documented as exhaustive over declared op
            // structs, and there was no recorded rationale for leaving the
            // other UIA twins out.
            "uia-model",
            "uia-provider",
            "permissions",
            "compact",
            "budget",
            "memory",
            "effort",
            "mode",
            "context-proposal",
            "approval.pending",
            "approval.resolve",
            "agents.graph",
            "security.events.list",
            "security.findings.list",
            "security.freeze.list",
            "security.samples.list",
            "security.verdicts.list",
            "add-workdir",
            "export",
            "usage",
            "bug-report",
            "approve",
            "deny",
            "review",
            "cancel",
            "retry",
            // W6b, same completeness-list gap as `uia-model`/`uia-provider`
            // above: already registered, never added here.
            "provider-concurrency",
            // This node: implemented, now registered, now listed.
            "uia-worker-model",
            "uia-effort",
            // Der einzige Weg,
            // über den ein Modell selbst eine Host-Freigabe für
            // `shell.exec` anfordern kann.
            "sandbox-lease",
            "models",
            "workbench",
            "kanban",
            "diary",
            "palace",
            "dream",
            "learn",
            "matrix",
            "jobs",
            // PL-97 D3: Harw-DoD-Befehl und seine drei lesenden Modell-Werkzeuge.
            "dod",
            "dod.status",
            "dod.findings",
            "dod.sensors",
            // PL-97 B2: der lesende Werkzeug-Index.
            "tool.index",
            harw_tools::spec::TOOL_DESCRIBE_NAME,
            harw_tools::discovery::TOOL_DISCOVER_NAME,
            "plan",
            "goal",
            "explore",
            "research",
            "research_deps",
            "research_web",
            "analyze",
            "work_driver.enqueue",
            "work_driver.status",
            "work_driver.stop",
            "intent_cycle.start",
            "intent_cycle.status",
            "intent_cycle.list",
            "intent_cycle.stop",
            "intent_cycle",
        ];

        for name in declared_names {
            assert!(
                registered_names.contains(name),
                "operation '{name}' is declared in harw-ops but not registered anywhere",
            );
        }

        // PL-100 WP1.2: die drei Triage-Werkzeuge sind deklariert, aber
        // bewusst nicht Teil einer Root-Registry; erreichbar sind sie über
        // `dod::dod_triage_operations` (Kind-Provider der Triage-Rollen;
        // der Werkzeug-Index liest ihre Beschreibungen direkt daraus).
        let triage: Vec<&str> = crate::dod::dod_triage_operations()
            .iter()
            .map(|op| op.meta().name)
            .collect();
        assert_eq!(triage, crate::dod::DOD_TRIAGE_OP_TOOLS);
        for name in triage {
            assert!(
                !registered_names.contains(name),
                "{name} must stay out of the root registries"
            );
        }
    }

    /// PL-100 O8/G1 (Plan §7 „Root hat genau 3 Werkzeuge"): eine Root-
    /// Session mit allen gegateten Flächen trägt genau die drei lesenden
    /// `dod.*` aus `dod::DOD_MODEL_TOOLS` als Modell-Werkzeuge, keines der
    /// Triage-Werkzeuge.
    #[test]
    fn root_sessions_expose_exactly_the_three_dod_read_tools() {
        let mut reg = OperationRegistry::new();
        register_all(&mut reg);
        super::register_plan_tools(&mut reg, &PlanToolConfig::enabled_defaults());
        super::register_work_driver_tools(&mut reg, &PlanToolConfig::enabled_defaults());
        super::register_intent_cycle_tools(&mut reg, &PlanToolConfig::enabled_defaults());
        // Fehler hier ließen nur Gateway-Werkzeuge fehlen, nie `dod.*` entstehen.
        let _ = super::gateway_ops::register_gateway(&mut reg);
        let _ = super::gateway_ops::register_gateway_diagnostics(&mut reg);

        let mut dod_model_tools: Vec<&str> = reg
            .iter()
            .map(|op| op.meta())
            .filter(|meta| {
                meta.surfaces
                    .iter()
                    .any(|surface| matches!(surface, harw_operations::Surface::ModelTool { .. }))
            })
            .map(|meta| meta.name)
            .filter(|name| name.starts_with("dod."))
            .collect();
        dod_model_tools.sort_unstable();
        let mut expected = crate::dod::DOD_MODEL_TOOLS;
        expected.sort_unstable();
        assert_eq!(dod_model_tools, expected);
        assert_eq!(
            harw_registry_defaults::profile::DOD_READ_TOOLS,
            crate::dod::DOD_MODEL_TOOLS
        );
        for name in harw_registry_defaults::profile::DOD_TRIAGE_TOOLS {
            assert!(reg.find_by_name(name).is_none(), "{name} reached the root");
        }
    }

    #[test]
    fn compact_describes_what_it_does() -> TestResult {
        let mut reg = OperationRegistry::new();
        register_all(&mut reg);

        let compact = reg
            .find_by_command("/compact")
            .ok_or(TestError::Missing("/compact must remain discoverable"))?;
        assert_eq!(compact.meta().name, "compact");
        assert_eq!(
            compact.meta().summary,
            "Verdichtet den Verlauf der laufenden Sitzung: ältere Nachrichten werden zusammengefasst, die neuesten bleiben wörtlich."
        );
        Ok(())
    }

    #[test]
    fn register_all_second_pass_rejects_duplicates() {
        use harw_operations::registry::RegistryError;
        use std::sync::Arc;

        let mut reg = OperationRegistry::new();
        register_all(&mut reg);
        let before = reg.len();
        assert_eq!(before, super::BASE_OP_COUNT);

        // Attempt to register HelpOperation a second time via the fallible path.
        // "help" is the first op registered, so it is the canonical first duplicate.
        let result = reg.try_register(Arc::new(super::help::HelpOperation));
        assert!(
            matches!(result, Err(RegistryError::DuplicateName { ref name }) if name == "help"),
            "expected DuplicateName {{ name: \"help\" }}, got: {result:?}",
        );

        // Registry must not have grown — the rejected op was not inserted.
        assert_eq!(
            reg.len(),
            before,
            "duplicate registration grew the registry"
        );
    }
}
