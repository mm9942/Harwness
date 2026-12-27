//! clap-basierte Kommandozeilen-Grammatik für `harw`.
//!
//! Ein Root-Parser mit optionalem Subcommand: globale Flags ([`GlobalArgs`])
//! gelten hinter jedem Befehl, die Chat-Flags ([`ChatArgs`]) sind an der
//! Wurzel geflattet, sodass `harw [PROMPT]` ohne Subcommand den Chat startet
//! (`Cli::command == None`). `--help`/`-h`/`--version` behandelt clap selbst.
//!
//! Die Grammatik ist nach Domänen auf Untermodule verteilt; alle Typen werden
//! hier per Glob re-exportiert, sodass jeder Pfad `crate::cli::X` stabil bleibt.
//! Typisierte Werte (`ValueEnum`s, Wert-Parser für `--log`/`--mode`/
//! `--approval`) liegen in [`values`] und speisen sowohl die
//! Parse-Validierung als auch die Shell-Completions. Den fertigen
//! clap-Befehl (inklusive deutscher Hilfe für `completions`) liefert
//! [`command`].

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{CommandFactory, Parser, Subcommand, ValueHint};

mod agent;
mod analyze;
mod attach;
mod auth;
mod channel;
mod cloud;
mod completions;
mod cycle;
mod debug;
mod dod;
mod gateway;
mod global;
mod jobs;
mod knowledge;
mod lens;
mod mcp;
mod model_admin;
mod models;
mod node;
#[cfg(all(unix, feature = "onion-operator-command-client"))]
mod operator_command;
mod pr_review;
mod project;
mod provider;
mod sandbox;
mod service;
mod session;
mod sessions_backfill;
mod settings;
mod skill;
#[cfg(all(unix, feature = "onion-terminal-client"))]
mod terminal;
mod tool;
mod uia;
pub mod values;

#[cfg(test)]
mod tests;

pub use agent::*;
pub use analyze::*;
pub use attach::*;
pub use auth::*;
pub use channel::*;
pub use cloud::*;
pub use completions::*;
pub use cycle::*;
pub use debug::*;
pub use dod::*;
pub use gateway::*;
pub use global::*;
pub use jobs::*;
pub use knowledge::*;
pub use lens::*;
pub use mcp::*;
pub use model_admin::*;
pub use models::*;
pub use node::*;
#[cfg(all(unix, feature = "onion-operator-command-client"))]
pub use operator_command::*;
pub use pr_review::*;
pub use project::*;
pub use provider::*;
pub use sandbox::*;
pub use service::*;
pub use session::*;
pub use sessions_backfill::*;
pub use settings::*;
pub use skill::*;
#[cfg(all(unix, feature = "onion-terminal-client"))]
pub use terminal::*;
pub use tool::*;
pub use uia::*;
pub use values::*;

/// Root-Parser des `harw`-Binaries.
#[derive(Debug, Parser)]
#[command(
    name = "harw",
    bin_name = "harw",
    version,
    about = "Harwness — eigenständiger Agent-Harness",
    subcommand_negates_reqs = true,
    subcommand_precedence_over_arg = true
)]
pub struct Cli {
    /// Globale Flags, die hinter jedem Befehl gelten.
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Chat-Flags an der Wurzel, damit `harw [PROMPT]` ohne Subcommand funktioniert.
    #[command(flatten)]
    pub chat: ChatArgs,
    /// Optionaler Subcommand; ohne diesen startet der Chat.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Liefert den vollständigen clap-Befehl von `harw`.
///
/// Entspricht [`Cli::command`], ergänzt um deutsche Hilfetexte für die
/// Argumente von `completions`, die aus dem gemeinsamen Completions-Crate
/// stammen. Hilfe-Ausgabe, Parse-Fehler und Shell-Completions sollten diesen
/// Befehl verwenden.
///
/// # Returns
/// Den fertig konfigurierten [`clap::Command`].
#[must_use]
pub fn command() -> clap::Command {
    Cli::command().mut_subcommand("completions", |sub| {
        sub.about("Erzeugt oder installiert Shell-Vervollständigungen.")
            .long_about(
                "Erzeugt oder installiert Shell-Vervollständigungen \
                 (bash, zsh, fish, elvish, powershell).",
            )
            .mut_arg("shell", |arg| {
                arg.help("Ziel-Shell; ohne Angabe wird sie aus $SHELL ermittelt.")
            })
            .mut_arg("install", |arg| {
                arg.help(
                    "Installiert das Vervollständigungsskript (ersetzt ältere Installationen).",
                )
            })
            .mut_arg("uninstall", |arg| {
                arg.help("Entfernt alle von harw angelegten Vervollständigungsdateien.")
            })
            .mut_arg("dry_run", |arg| {
                arg.help("Zeigt nur, was --install bzw. --uninstall ändern würde.")
            })
            .mut_arg("all_binaries", |arg| {
                arg.help(
                    "Installiert bzw. entfernt die Vervollständigungen auch für alle \
                     weiteren harw-Programme im PATH.",
                )
            })
    })
}

/// Alle Subcommands von `harw`.
///
/// Die Reihenfolge der Varianten bestimmt die Reihenfolge in `harw --help`.
/// Versteckte Varianten (`hide = true`) sind ältere Schreibweisen, die
/// weiterhin geparst werden; `main.rs` leitet sie mit einem Hinweis auf den
/// neuen Namen um.
#[derive(Debug, Subcommand)]
pub enum Command {
    // ── Arbeiten ────────────────────────────────────────────────────────
    /// Startet den interaktiven Chat, optional mit einem ersten Prompt.
    Chat(ChatArgs),
    /// Führt einen einzelnen Prompt ohne Rückfragen aus und beendet sich danach.
    Exec(ExecArgs),
    /// Analysiert die Crate-Abhängigkeiten im Workspace und bearbeitet sie der Reihe nach.
    Analyze(AnalyzeArgs),
    /// Listet, zeigt oder setzt gespeicherte Sitzungen fort.
    #[command(visible_alias = "sessions")]
    Session {
        /// Auszuführende Sitzungs-Aktion.
        #[command(subcommand)]
        action: SessionAction,
    },
    /// Hängt sich an eine laufende Host-Sitzung an (lokaler Socket oder Own-Cloud-Host).
    Attach(AttachArgs),
    /// Zeigt freigegebene Diagnoseereignisse von Android und Server über den eingerichteten Onion-Host.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Diagnose(crate::diagnose::Args),
    /// Verwaltet Terminals auf einem gepinnten Onion-Knoten.
    #[cfg(all(unix, feature = "onion-terminal-client"))]
    Terminal(TerminalArgs),
    /// Führt exakt freigegebene Operatorbefehle auf einem gepinnten Onion-Knoten aus.
    #[cfg(all(unix, feature = "onion-operator-command-client"))]
    #[command(name = "command")]
    OperatorCommand(OperatorCommandArgs),

    // ── Konfiguration ───────────────────────────────────────────────────
    /// Zeigt und ändert Konfigurationswerte und Freigaben; ohne Unterbefehl startet ein Menü.
    #[command(visible_alias = "settings")]
    Config {
        /// Auszuführende Konfigurations-Aktion; ohne Angabe startet das Menü.
        #[command(subcommand)]
        action: Option<SettingsAction>,
    },
    /// Verwaltet die Modell-Anbieter.
    Provider {
        /// Auszuführende Anbieter-Aktion.
        #[command(subcommand)]
        action: ProviderAction,
    },
    /// Verwaltet Modelle und das Standardmodell; ohne Unterbefehl werden sie gelistet.
    #[command(visible_alias = "models")]
    Model {
        /// Auszuführende Modell-Aktion; ohne Angabe wird gelistet.
        #[command(subcommand)]
        action: Option<ModelsAction>,
    },
    /// Verwaltet Zugangsdaten für Anbieter.
    Auth {
        /// Auszuführende Auth-Aktion.
        #[command(subcommand)]
        action: AuthAction,
    },
    /// Gibt Projektverzeichnisse frei oder entzieht die Freigabe.
    Project {
        /// Auszuführende Freigabe-Aktion.
        #[command(subcommand)]
        action: ProjectAction,
    },

    // ── Agenten und Wissen ──────────────────────────────────────────────
    /// Verwaltet Agentin, Skills und Plugins.
    Agent {
        /// Auszuführende Agenten-Aktion.
        #[command(subcommand)]
        action: AgentAction,
    },
    /// Verwaltet Wissensindex, Gedächtnis und Kontext-Vorschläge.
    Knowledge {
        /// Auszuführende Wissens-Aktion.
        #[command(subcommand)]
        action: KnowledgeAction,
    },
    /// Zeigt und steuert Hintergrundaufträge.
    Jobs {
        /// Auszuführende Auftrags-Aktion.
        #[command(subcommand)]
        action: JobsAction,
    },
    /// Zeigt und beendet Intent-Cycle-Aufträge.
    Cycle {
        /// Auszuführende Cycle-Aktion.
        #[command(subcommand)]
        action: CycleAction,
    },
    /// Zeigt Skills, sagt ohne Modellaufruf voraus, welche Skill-Abschnitte
    /// eine Aufgabe triggert, und prüft Skill-Verzeichnisse.
    ///
    /// `list`, `show` und `preview` laufen über dieselbe Operation wie der
    /// Chat-Befehl `/skills`. Exit-Codes: 0 ok, 1 Fehlschlag (auch: `validate`
    /// beanstandet etwas), 2 Aufruf.
    Skill {
        /// Auszuführende Skill-Aktion.
        #[command(subcommand)]
        action: SkillAction,
    },
    /// Zeigt den Werkzeug-Index: Werkzeugfamilien, je Werkzeug Klasse,
    /// Kurzbeschreibung, verknüpften Skill und Profile.
    ///
    /// Dieselben Daten wie das Modell-Werkzeug `tool.index`; liest nur
    /// eingebaute Daten dieses Programms, keine Konfiguration. Exit-Codes:
    /// 0 ok, 1 unbekannte Familie bzw. unbekanntes Werkzeug, 2 Aufruf.
    Tool {
        /// Auszuführende Index-Aktion.
        #[command(subcommand)]
        action: ToolAction,
    },
    /// Räumt ephemere Daten (Logs, Caches, Spools) nach den Aufbewahrungsregeln auf.
    ///
    /// Reiht einen Hintergrundauftrag ein und kehrt sofort mit der Auftrags-ID
    /// zurück (Status und Abbruch über `harw jobs`). Ohne `--apply` nur ein
    /// Probelauf. Sicherheitsrelevante Klassen werden nur mit ausdrücklichem
    /// `[retention.<klasse>] enabled = true` gelöscht.
    Cleanup {
        /// Löscht wirklich (nur erlaubte Klassen); ohne Flag ein Probelauf.
        #[arg(long)]
        apply: bool,
        /// Nur diese Klasse (wiederholbar); Standard sind alle Klassen.
        #[arg(long = "class", value_name = "ID")]
        classes: Vec<String>,
        /// Frist des Auftrags in Sekunden (Vorgabe 60).
        #[arg(long, value_name = "SECS")]
        deadline_secs: Option<u64>,
    },
    /// Holt einen GitHub-PR read-only, legt den Diff als Fixture ab und
    /// reviewt ihn mit dem Agenten `github-pr-reviewer`.
    ///
    /// Der Diff ist nicht vertrauenswürdiger Input; Veröffentlichung auf
    /// GitHub passiert nur mit `--post` plus interaktiver Bestätigung und
    /// ist bis R5 nicht implementiert (bewusster Abbruch statt stiller
    /// Veröffentlichung).
    PrReview(PrReviewArgs),

    // ── Dienste ─────────────────────────────────────────────────────────
    /// Inspect a locally selected cloud workload policy; never contacts a worker.
    Cloud {
        /// Select an offline policy operation.
        #[command(subcommand)]
        action: CloudAction,
    },
    /// Startet den Hintergrunddienst mit Agenten und Kanälen oder verwaltet seine Dienst-Einheit.
    Gateway {
        /// Dienst-Aktion; ohne Unterbefehl läuft der Dienst im Vordergrund.
        #[command(subcommand)]
        action: Option<GatewayAction>,
        /// Zusätzliche Telemetrie-Exportziele (Vorgabe: beide aus).
        #[command(flatten)]
        telemetry: TelemetryArgs,
        /// Opt-in: zusätzlich die Sitzungs-Kontrollebene (`harw.session.v1`) auf
        /// einem lokalen Unix-Socket (Modus 0600, privates Verzeichnis 0700)
        /// anbieten. Ohne Wert: `$XDG_RUNTIME_DIR/harw/session.sock`, sonst
        /// `<profil>/session-host/run/session.sock`. Ein Pfad nur als
        /// `--session-socket=PFAD`. Schlägt der Start fehl, endet der Dienst
        /// mit Fehler.
        #[arg(
            long,
            value_name = "PATH",
            value_hint = ValueHint::FilePath,
            num_args = 0..=1,
            require_equals = true
        )]
        session_socket: Option<Option<PathBuf>>,
    },
    /// Startet den lokalen MCP-Server über HTTP.
    Serve {
        /// Statt der Home-Konfiguration genau dieses Verzeichnis verwenden.
        #[arg(long, value_name = "DIR", value_hint = ValueHint::DirPath)]
        config_dir: Option<PathBuf>,
    },
    /// Executes one previously admitted local WorkDriver job.
    #[command(name = "__local-work-driver", hide = true)]
    LocalWorkDriver { work_id: String },
    /// Execute a single owner-authorized and ticketed Personal UIA cycle.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[command(name = "__local-intent-cycle", hide = true)]
    LocalPersonalCycle { work_id: String },
    /// Startet die lokale Web-Oberfläche (Kontrollebene) auf einem Unix-Socket.
    ///
    /// Ohne Flag bindet sie `<home>/web.sock` (Entwicklungs-Rückfall). Mit
    /// `--system` bindet sie `/run/harw/infra/control.sock` (Modus 0660) und
    /// fällt nie auf das Home zurück; `--systemd-socket` übernimmt den von
    /// systemd übergebenen Socket.
    Web {
        /// Socket-Pfad überschreiben (Vorgabe: `<home>/web.sock`, mit
        /// `--system` `/run/harw/infra/control.sock`).
        #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
        socket: Option<PathBuf>,
        /// Systembetrieb: `/run/harw/infra/control.sock`, Modus 0660, kein
        /// Rückfall auf `<home>/web.sock`.
        #[arg(long)]
        system: bool,
        /// Den von systemd übergebenen Socket übernehmen (LISTEN_PID/LISTEN_FDS=1);
        /// impliziert `--system`, bindet selbst nichts.
        #[arg(long, conflicts_with_all = ["socket", "socket_group"])]
        systemd_socket: bool,
        /// Gruppe (Name oder GID) des selbst gebundenen System-Sockets; ohne
        /// Angabe bleibt die Gruppe unverändert.
        #[arg(long, value_name = "GROUP", requires = "system")]
        socket_group: Option<String>,
        /// Zusätzlich im eigenen Tailnet erreichbar machen: lauscht auf der
        /// Tailnet-Adresse dieses Knotens (nie öffentlich), lässt nur per
        /// `tailscaled`-whois identifizierte Geräte durch und gibt ihnen den
        /// Tier Operator.
        #[arg(long)]
        tailnet: bool,
        /// TCP-Port auf der Tailnet-Adresse (mit `--tailnet`).
        #[arg(long, value_name = "PORT", default_value_t = harw_tailscale::DEFAULT_TAILNET_PORT, requires = "tailnet")]
        tailnet_port: u16,
    },
    /// Verwaltet den Hintergrunddienst (systemd/launchd).
    Service {
        /// Auszuführende Dienst-Aktion.
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Richtet die MCP-Verbindung ein oder prüft sie.
    Mcp {
        /// Auszuführende MCP-Aktion.
        #[command(subcommand)]
        action: McpAction,
    },
    /// Bindet Nachrichtenkanäle wie Telegram an.
    Channel {
        /// Auszuführende Kanal-Aktion.
        #[command(subcommand)]
        action: ChannelAction,
    },
    /// Verwaltet die enrollten Geräte des Own-Cloud-Listeners (`node-devices.conf`).
    Device {
        /// Auszuführende Geräte-Aktion.
        #[command(subcommand)]
        action: DeviceAction,
    },
    /// Verwaltet das Admin-Konto und den Geräte-Enrollment-Webdienst (`harw admin serve`).
    Admin {
        /// Auszuführende Admin-Aktion.
        #[command(subcommand)]
        action: AdminAction,
    },
    /// Zeigt den Zustand des Own-Cloud-Listeners dieses Knotens.
    Node {
        /// Auszuführende Knoten-Aktion.
        #[command(subcommand)]
        action: NodeAction,
    },

    // ── System ──────────────────────────────────────────────────────────
    /// Legt das Harwness-Verzeichnis an, falls es noch fehlt.
    Init,
    /// Richtet Anbieter, Modell und optional einen Kanal Schritt für Schritt ein.
    Onboard,
    /// Liest den lokalen Einrichtungsstand ohne Modell oder Anmeldung.
    Setup {
        #[command(subcommand)]
        action: SetupAction,
    },
    /// Listet die einkompilierten optionalen Onion-Funktionen, unabhängig von der Host-Konfiguration.
    Features,
    /// Prüft Konfiguration und Verweise auf Fehler.
    Doctor {
        /// Statt der Home-Konfiguration genau dieses Verzeichnis prüfen.
        #[arg(long, value_name = "DIR", value_hint = ValueHint::DirPath)]
        config_dir: Option<PathBuf>,
    },
    /// Sucht im gewählten Kanal nach einer neuen Version und installiert sie.
    ///
    /// Der Kanal ist `stable` oder `beta`; `--channel` wechselt ihn dauerhaft.
    /// Mit `--check` wird nur geprüft; Exit-Code 10 heißt „neuere Version verfügbar“.
    /// `--rollback` holt die Programme vor dem letzten Update zurück.
    Update {
        /// Nur prüfen und Stand anzeigen, nichts installieren.
        #[arg(long, conflicts_with_all = ["yes", "dismiss", "restart", "rollback"])]
        check: bool,
        /// Ohne Rückfrage installieren; startet allein keinen Dienst neu.
        #[arg(long, short = 'y', conflicts_with = "dismiss")]
        yes: bool,
        /// Den Start-Hinweis auf die bekannte neueste Version ausblenden.
        #[arg(long, conflicts_with_all = ["channel", "restart", "rollback"])]
        dismiss: bool,
        /// Update-Kanal wählen und merken (mit `--check` nur einmalig abfragen).
        #[arg(long, value_enum, value_name = "KANAL")]
        channel: Option<crate::update_cmd::ChannelArg>,
        /// Danach die harw-Dienste neu starten, die noch die alte Version benutzen.
        #[arg(long)]
        restart: bool,
        /// Die Programme vor dem letzten Update als Satz zurückholen.
        #[arg(long, conflicts_with = "channel")]
        rollback: bool,
    },
    /// Tailscale: Zustand des eigenen Knotens (Zugang über `harw web --tailnet`).
    Tailscale {
        /// Auszuführende Tailscale-Aktion.
        #[command(subcommand)]
        action: TailscaleAction,
    },
    /// Harw-DoD (Detect · Orient · Defend): Zustand, Befunde, Sensoren,
    /// Diagnose und Dienststeuerung der Sicherheitssuite.
    ///
    /// Lesende Aktionen laufen als jede Person; `enable`, `disable`,
    /// `restart` und `warden enable|disable` nur als root. Exit-Codes: 0 ok,
    /// 1 Fehlschlag, 2 Aufruf, 3 verweigert (nicht root, kein gültiges
    /// `active_profile`).
    Dod {
        /// Auszuführende Harw-DoD-Aktion.
        #[command(subcommand)]
        action: DodAction,
    },
    /// Deinstalliert Harwness ganz oder teilweise.
    Uninstall {
        /// Zu entfernende Bereiche: service, state, workspace, binary.
        #[arg(long, value_enum, value_delimiter = ',')]
        scope: Vec<UninstallScope>,
        /// Nur anzeigen, was entfernt würde.
        #[arg(long)]
        dry_run: bool,
        /// Nicht rückfragen (nicht-interaktiv erforderlich).
        #[arg(long)]
        yes: bool,
    },
    /// Erzeugt oder installiert Shell-Vervollständigungen.
    #[command(name = "completions", alias = "completion")]
    Completions(CompletionsCommand),
    /// Speichert einen lokalen Fehlerbericht, ohne ihn zu versenden.
    BugReport {
        /// Berichtsart (z. B. `manual`, `crash`).
        #[arg(long = "type", value_hint = ValueHint::Other)]
        report_type: Option<String>,
        /// Kurztitel des Berichts.
        #[arg(long, value_hint = ValueHint::Other)]
        title: Option<String>,
        /// Betroffener Bereich.
        #[arg(long, value_hint = ValueHint::Other)]
        area: Option<String>,
        /// Beobachteter Fehlermodus.
        #[arg(long = "failure-mode", value_hint = ValueHint::Other)]
        failure_mode: Option<String>,
        /// Optionale Aufgabenkategorie.
        #[arg(long = "task-category", value_hint = ValueHint::Other)]
        task_category: Option<String>,
        /// Freitext-Beschreibung des Vorfalls.
        #[arg(long = "what-happened", value_hint = ValueHint::Other)]
        what_happened: Option<String>,
        /// Optionale, bereits geschwärzte Aussage des Nutzers.
        #[arg(long = "what-user-said", value_hint = ValueHint::Other)]
        what_user_said: Option<String>,
        /// Optionale Reproduktionsschritte.
        #[arg(long, value_hint = ValueHint::Other)]
        repro: Option<String>,
        /// Optionale Beleg-Ausschnitte.
        #[arg(long, value_hint = ValueHint::Other)]
        evidence: Option<String>,
    },
    /// Zeigt, welche Werkzeuge direkt auf dem Host laufen dürfen.
    Sandbox {
        /// Auszuführende Sandbox-Aktion; ohne Angabe wird der Status gezeigt.
        #[command(subcommand)]
        action: Option<SandboxAction>,
    },
    /// Diagnosewerkzeuge für Entwickler.
    Debug {
        /// Auszuführende Diagnose-Aktion.
        #[command(subcommand)]
        action: DebugAction,
    },
    /// Wählt Prozesse gezielt aus und beendet sie zuverlässig (nur Linux).
    ///
    /// Alle folgenden Argumente gehen unverändert an das Kill-Werkzeug;
    /// `harw kill --help` zeigt dessen eigene Hilfe.
    #[command(disable_help_flag = true)]
    Kill {
        /// Argumente für das Kill-Werkzeug (z. B. `-p NAME`, `--pid PID`, `--dry-run`).
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            num_args = 0..,
            value_name = "KILLER_ARGS",
            value_hint = ValueHint::Other
        )]
        args: Vec<OsString>,
    },

    // ── Versteckte ältere Schreibweisen ─────────────────────────────────
    /// Ältere Schreibweise von `harw channel connect`.
    #[command(hide = true)]
    Connect {
        /// Kanal-Art (derzeit nur `telegram`).
        #[arg(long, value_enum)]
        channel: Channel,
        /// Einmaligen Code nach einer `/pair CODE`-Nachricht an den Bot einlösen.
        #[arg(long, value_name = "CODE", value_hint = ValueHint::Other)]
        pair: Option<String>,
    },
    /// Ältere Schreibweise von `harw knowledge index`.
    #[command(hide = true)]
    Lens {
        /// Auszuführende Index-Aktion; ohne Angabe wird der Stand gezeigt.
        #[command(subcommand)]
        action: Option<LensAction>,
    },
    /// Verwaltet installierte UIAs, persönliche Instanzen und Freigaben.
    Uia {
        /// Auszuführende Aktion.
        #[command(subcommand)]
        action: UiaAction,
    },
    /// Ältere Schreibweise von `harw model catalog`.
    #[command(hide = true)]
    Catalog {
        /// Modell-Listen aus models.dev aktualisieren.
        #[arg(long)]
        refresh: bool,
    },
    /// Ältere Schreibweise von `harw debug echo`.
    #[command(hide = true)]
    Run {
        /// Die Eingabezeile.
        #[arg(required = true, num_args = 1.., value_hint = ValueHint::Other)]
        input: Vec<String>,
    },
    /// Ältere Schreibweise von `harw debug classify`.
    #[command(hide = true)]
    Classify {
        /// Die einzuordnende Eingabe.
        #[arg(required = true, num_args = 1.., value_hint = ValueHint::Other)]
        input: Vec<String>,
    },
    /// Ältere Schreibweise von `harw dod install --print-systemd`: zeigt die
    /// eingebetteten systemd-Systemunits aus `deploy/`.
    ///
    /// Die DoD-Units installiert `make -C harw-dod install` aus derselben Quelle;
    /// dieser Befehl installiert nichts, er gibt nur aus.
    #[command(hide = true)]
    Install {
        /// Eingebettete systemd-Unit ausgeben (z. B. `harw-warden.socket`); ohne UNIT alle.
        #[arg(long, value_name = "UNIT", num_args = 0..=1, value_hint = ValueHint::Other)]
        print_systemd: Option<Option<String>>,
    },
}

/// Deterministische Systemeinrichtung.
#[derive(Debug, Subcommand)]
pub enum SetupAction {
    /// Gibt den redigierten Einrichtungsstand als JSON aus.
    Status,
    /// Zeigt den geplanten Ablauf und die dafür erforderlichen Freigaben.
    Plan(crate::setup_cmd::PlanCommand),
    /// Setzt die bestätigte Einrichtung am letzten belegten Schritt fort.
    Resume(crate::setup_cmd::ResumeArgs),
    /// Prüft den gespeicherten Stand gegen die lokalen Nachweise.
    Verify(crate::setup_cmd::VerifyArgs),
    /// Legt für ein Ziel einen Einrichtungsplan an. Genehmigt und ändert keinen Schritt.
    Start {
        /// Umfang der gewünschten Einrichtung. Ohne Angabe werden die Möglichkeiten gezeigt.
        #[arg(long, value_enum)]
        topology: Option<crate::setup_cmd::StartTarget>,
    },
    /// Zeigt den Fortschritt des Einrichtungsplans aus Belegen und lokaler Prüfung.
    Progress {
        /// Lesbare Tabelle mit denselben Kennungen statt JSON ausgeben.
        #[arg(long)]
        text: bool,
    },
    /// Nennt den nächsten offenen Schritt und den passenden Befehl.
    Next,
    /// Überspringt einen optionalen Schritt. Davon abhängige Schritte entfallen.
    Skip {
        /// Zu überspringender Schritt.
        #[arg(long, value_enum)]
        step: crate::setup_cmd::StepId,
    },
    /// Nimmt einen übersprungenen Schritt wieder in den Plan auf.
    Unskip {
        /// Wieder aufzunehmender Schritt.
        #[arg(long, value_enum)]
        step: crate::setup_cmd::StepId,
    },
    /// Beendet den Einrichtungsplan. Belege und bereits erfolgte Änderungen bleiben.
    Cancel,
    /// Zeigt den vorgemerkten Einrichtungsvorschlag und den passenden Prüfbefehl. Genehmigt nichts.
    Proposals,
    /// Prüft den Stand und fragt auf Wunsch die Einrichtungshilfe. Merkt höchstens einen Vorschlag vor.
    HelpChat,
}

/// Aktionen des `harw tailscale`-Subcommands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::Subcommand)]
pub enum TailscaleAction {
    /// Zeigt, ob `tailscaled` erreichbar und verbunden ist, samt Knotenname
    /// und Tailnet-Adressen.
    Status,
}
