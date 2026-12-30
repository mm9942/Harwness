//! Grammatik von `harw agent`: Agentin, Skills und Plugins verwalten, eine
//! UIA als Persona-Datei weitergeben (`uia-export`, `uia-import`), und der
//! Agenten-Compiler (#22 Welle 2B: `check`, `build`, `inspect`, `graph`,
//! `explain`, `new`, `fmt`, `diff`, `test`, `run`, `versions`, `use`,
//! `clean`, `doctor`). Jeder Befehl kennt das globale `--json`.

use std::path::PathBuf;

use clap::{Subcommand, ValueHint};

/// Aktionen des `harw agent`-Subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum AgentAction {
    /// Verwaltet lokale Freigaben für interne Agentenwerkzeuge.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Tools {
        #[command(subcommand)]
        action: ToolGrantAction,
    },
    /// Richtet interaktiv eine neue Benutzeroberflächen-Agentin ein.
    UiaNew,
    /// Gibt Name und Persona einer UIA als TOML-Datei aus, ohne Chats,
    /// Erinnerungen, Schlüssel, Modelle oder Rechte.
    UiaExport(UiaExportArgs),
    /// Zeigt eine exportierte Persona-Datei als Vorschau und legt daraus nach
    /// Bestätigung eine neue, inaktive UIA an.
    UiaImport(UiaImportArgs),
    /// Listet die startbaren Agenten (eingebaut und benutzerdefiniert) mit
    /// Rolle, Herkunft und Beschreibung; optional gefiltert.
    List {
        /// Optionaler Suchbegriff (Name oder Beschreibung).
        #[arg(value_name = "SUCHE", value_hint = ValueHint::Other)]
        query: Option<String>,
    },
    /// Verwaltet die Skills des aktiven Profils.
    Skills {
        /// Argumente für die Skill-Verwaltung (z. B. `list`).
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            num_args = 0..,
            value_name = "ARGS",
            value_hint = ValueHint::Other
        )]
        args: Vec<String>,
    },
    /// Prüft Definitionen (Parsen, Auflösen, Senken, Compiler-Pässe) und
    /// zeigt Diagnosen mit Code, Datei:Zeile, Hilfe und Ausschnitt; Exit-Code 1
    /// bei Fehlern. Ohne Argument: alle eigenen Definitionen.
    Check {
        /// Definitionsnamen oder Pfade (Ordner mit `definition.toml` oder Datei).
        #[arg(value_name = "NAME|PFAD", value_hint = ValueHint::AnyPath)]
        targets: Vec<String>,
    },
    /// Prüft ein lokales Relationspaket und dessen UIA-Artefakt ohne Build oder Aktivierung.
    CheckRelations {
        /// Vertrauenswürdiges lokales Eingabeverzeichnis.
        #[arg(value_name = "VERZEICHNIS", value_hint = ValueHint::DirPath)]
        directory: PathBuf,
        /// Separat freigegebener Digest der Relations-IR.
        #[arg(long, value_parser = harw_agent_compiler::commands::parse_work_release)]
        release: String,
        /// Separat freigegebener Digest des Feldlayouts.
        #[arg(long, value_parser = harw_agent_compiler::commands::parse_work_release)]
        layout: String,
        /// Erwartetes Ziel-Triple.
        #[arg(long, value_name = "TRIPLE")]
        target: String,
    },
    /// Prüft ein lokales Memory/Dream-Kontextpaket ohne Build oder Aktivierung.
    CheckMemoryContext {
        #[arg(value_name = "VERZEICHNIS", value_hint = ValueHint::DirPath)]
        directory: PathBuf,
        /// Separat ausgewählter Verwendungszweck.
        #[arg(long, value_parser = ["memory", "dream"])]
        role: String,
        #[arg(long, value_parser = harw_agent_compiler::commands::parse_work_release)]
        release: String,
        #[arg(long, value_parser = harw_agent_compiler::commands::parse_work_release)]
        layout: String,
        #[arg(long, value_name = "TRIPLE")]
        target: String,
    },
    /// Prüft ein separates lokales Encoder-Produkt und generiert optional dessen native Crate.
    PrepareCommandEvidence {
        #[arg(value_name = "VERZEICHNIS", value_hint = ValueHint::DirPath)]
        directory: PathBuf,
        /// Separat freigegebener AdvisoryIR-Digest.
        #[arg(long, value_parser = harw_agent_compiler::commands::parse_work_release)]
        release: String,
        /// Separat freigegebener Ausführungspartitions-Digest.
        #[arg(long, value_parser = harw_agent_compiler::commands::parse_work_release)]
        partition: String,
        #[arg(long, value_name = "TRIPLE")]
        target: String,
        #[arg(long, value_name = "NAME")]
        home_name: String,
        #[arg(long, value_name = "DIR", value_hint = ValueHint::DirPath)]
        harw_src: PathBuf,
        /// Ohne Ausgabe nur prüfen. Neues Verzeichnis, kein Überschreiben.
        #[arg(long, value_name = "DIR", value_hint = ValueHint::DirPath)]
        output: Option<PathBuf>,
    },
    /// Prüft eine separate lokale Goal-, Plan- oder Job-History-ModelIR und rendert optional eine native Crate.
    PrepareLocalHistory {
        #[arg(value_name = "VERZEICHNIS", value_hint = ValueHint::DirPath)]
        directory:PathBuf,
        #[arg(long,value_parser=["goal","plan","job"])]
        kind:String,
        #[arg(long,value_parser=harw_agent_compiler::commands::parse_work_release)]
        release:String,
        #[arg(long,value_parser=harw_agent_compiler::commands::parse_work_release)]
        partition:String,
        #[arg(long,value_name="TRIPLE")]
        target:String,
        #[arg(long,value_name="NAME")]
        home_name:String,
        #[arg(long,value_name="DIR",value_hint=ValueHint::DirPath)]
        harw_src:PathBuf,
        /// Ohne Ausgabe nur prüfen. Neues Verzeichnis, kein Build.
        #[arg(long,value_name="DIR",value_hint=ValueHint::DirPath)]
        output:Option<PathBuf>,
    },
    /// Kompiliert einen Agenten nach `~/.harw/bin/<name>` (versioniert).
    Build {
        /// Definitionsname oder Pfad.
        #[arg(value_name = "NAME|PFAD", value_hint = ValueHint::AnyPath)]
        agent: String,
        /// Eingebaute Schnittstellen (überschreibt `[binary].interfaces`):
        /// cli, repl, mcp, http, tui.
        #[arg(long = "interface", value_delimiter = ',', value_name = "LISTE")]
        interface: Vec<String>,
        /// Wählt das native Backend. Ohne `--check-work-product` baut Cargo die erzeugte Crate.
        #[arg(long, conflicts_with = "artifact_only")]
        native: bool,
        /// Nur das Artefakt (`.harwa`), ohne Runner.
        #[arg(long)]
        artifact_only: bool,
        /// Runner-Binary (Vorgabe: neben `harw`, dann `~/.harw`).
        #[arg(long, value_name = "PFAD", value_hint = ValueHint::FilePath)]
        runner: Option<PathBuf>,
        /// Zusätzliche Kopie des Ergebnisses (Datei oder Ordner).
        #[arg(short = 'o', long = "output", value_name = "PFAD", value_hint = ValueHint::AnyPath)]
        output: Option<PathBuf>,
        /// Ziel-Triple (Vorgabe: der Host).
        #[arg(long = "target", value_name = "TRIPLE")]
        target_triple: Option<String>,
        /// harw-Quellen für `--native` (Vorgabe: `HARW_SRC`, dann der
        /// Installationsvermerk von `make install`).
        #[arg(long, value_name = "DIR", value_hint = ValueHint::DirPath)]
        harw_src: Option<PathBuf>,
        /// Bindet das Work-Modell der UIA an den freigegebenen ModelIR-Digest (64 Hexzeichen).
        #[arg(
            long,
            value_name = "DIGEST",
            value_parser = harw_agent_compiler::commands::parse_work_release,
            requires_all = ["native", "harw_src"],
            conflicts_with_all = ["runner", "artifact_only"]
        )]
        work_release: Option<String>,
        /// Prüft das ausgewählte Work-Produkt ohne Cargo-Aufruf, Installation oder Ausführung.
        #[arg(
            long,
            requires_all = ["native", "harw_src", "work_release"],
            conflicts_with_all = ["runner", "artifact_only", "output"]
        )]
        check_work_product: bool,
        /// Auswahl des eingebetteten Transports durch den Betreiber.
        #[arg(long, value_name = "PROFIL")]
        transport_profile: Option<harw_agent_artifact::TransportProfile>,
    },
    /// Zeigt Manifest, Hashes, Schnittstellen, Skills, Kinder und Modelle
    /// eines Binaries, Artefakts oder installierten Agenten.
    Inspect {
        /// Datei oder Name in `~/.harw/bin`.
        #[arg(value_name = "BINARY|ARTEFAKT|NAME", value_hint = ValueHint::AnyPath)]
        target: String,
    },
    /// Delegations-, Auflösungs- und Rechte-Graphen.
    Graph {
        /// Definitionsname oder Pfad.
        #[arg(value_name = "NAME|PFAD", required_unless_present = "all")]
        agent: Option<String>,
        /// Alle eigenen Definitionen.
        #[arg(long)]
        all: bool,
        /// text, dot, mermaid oder json.
        #[arg(long, default_value = "text", value_name = "FORMAT")]
        format: String,
        /// delegation, resolution, rights oder all.
        #[arg(long, default_value = "all", value_name = "ART")]
        kind: String,
    },
    /// Erklärt die Herkunft von IR-Werten (Schicht, Datei:Zeile, Patch) oder
    /// einen Diagnose-Code (`HARW-PATCH-003`).
    Explain {
        /// Definitionsname, Pfad oder Diagnose-Code.
        #[arg(value_name = "NAME|CODE")]
        target: String,
        /// Feldpfad (`tools.admitted`, `spawn.max_depth`, `tool:fs.read`).
        #[arg(value_name = "FELD")]
        field: Option<String>,
    },
    /// Legt eine kommentierte `definition.toml` samt `system.md` an.
    New {
        /// Agentenname (`[a-z0-9-]`).
        #[arg(value_name = "NAME")]
        name: String,
        /// worker oder child-orchestrator.
        #[arg(long, default_value = "worker", value_name = "ROLLE")]
        role: String,
        /// Basisdefinition (Vorgabe: die Basis der Rolle).
        #[arg(long, value_name = "ID")]
        extends: Option<String>,
        /// Zielordner (Vorgabe: `~/.harw/agents/<name>`).
        #[arg(long, value_name = "DIR", value_hint = ValueHint::DirPath)]
        dir: Option<PathBuf>,
    },
    /// Formatiert Definitionen kanonisch (Kommentare bleiben erhalten).
    Fmt {
        /// Dateien oder Ordner (Vorgabe: `agents/` aller Layer).
        #[arg(value_name = "PFAD", value_hint = ValueHint::AnyPath)]
        paths: Vec<PathBuf>,
        /// Nur prüfen; Exit-Code 1, wenn etwas neu formatiert würde.
        #[arg(long)]
        check: bool,
    },
    /// IR-Differenz zweier Definitionen, Versionen (`name@version`) oder
    /// Artefakte, Rechte-Delta zuerst.
    Diff {
        /// Linke Seite.
        #[arg(value_name = "A")]
        left: String,
        /// Rechte Seite.
        #[arg(value_name = "B")]
        right: String,
    },
    /// Validiert, baut im Speicher und führt die Beispielfälle aus `tests/*.toml` aus.
    Test {
        /// Definitionsname oder Pfad (Vorgabe: alle mit `tests/`).
        #[arg(value_name = "NAME|PFAD")]
        agent: Option<String>,
    },
    /// Führt ein Artefakt direkt aus (braucht den Runner, #22 Welle 3).
    Run {
        /// Artefakt oder Name.
        #[arg(value_name = "ARTEFAKT|NAME")]
        target: String,
        /// Auftrag.
        #[arg(trailing_var_arg = true, num_args = 0.., value_name = "PROMPT")]
        prompt: Vec<String>,
    },
    /// Listet die installierten Versionen eines kompilierten Agenten.
    Versions {
        /// Name in `~/.harw/bin`.
        #[arg(value_name = "NAME")]
        name: String,
    },
    /// Schaltet `~/.harw/bin/<name>` auf eine andere Version um.
    Use {
        /// Name in `~/.harw/bin`.
        #[arg(value_name = "NAME")]
        name: String,
        /// Version, Digest-Präfix oder Versionsordner.
        #[arg(value_name = "VERSION|DIGEST")]
        version: String,
    },
    /// Räumt den nativen Build-Cache und alte Versionen auf.
    Clean {
        /// Alles außer den aktuellen Versionen.
        #[arg(long)]
        all: bool,
        /// Cache-Einträge, die so viele Tage unbenutzt sind.
        #[arg(long, value_name = "TAGE")]
        older_than: Option<u64>,
        /// Ältere Versionen je Agent, die bleiben (Vorgabe 3).
        #[arg(long, value_name = "N")]
        keep: Option<usize>,
        /// Nur anzeigen, was entfernt würde.
        #[arg(long)]
        dry_run: bool,
    },
    /// Prüft Runner, native Voraussetzungen, Installationsvermerk, Cache
    /// und `~/.harw/bin` im PATH.
    Doctor,
    /// Schreibt den Installationsvermerk `~/.harw/install.toml` (für `make install`).
    #[command(hide = true)]
    InstallRecord {
        /// Die harw-Quellen.
        #[arg(long, value_name = "DIR")]
        source_dir: Option<PathBuf>,
        /// Wohin harw installiert wurde.
        #[arg(long, value_name = "DIR")]
        bindir: Option<PathBuf>,
    },
    /// Baut die aktive UIA automatisch, falls nötig (Start, `make install`).
    #[command(hide = true)]
    AutoBuildUia {
        /// Die Sperre des Hintergrundstarts danach freigeben.
        #[arg(long)]
        release_lock: bool,
    },
    /// Verwaltet die Plugins des aktiven Profils.
    Plugins {
        /// Argumente für die Plugin-Verwaltung (z. B. `list`).
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            num_args = 0..,
            value_name = "ARGS",
            value_hint = ValueHint::Other
        )]
        args: Vec<String>,
    },
}

/// Argumente von `harw agent uia-export`.
#[derive(Debug, Clone, clap::Args)]
pub struct UiaExportArgs {
    /// Ordnername oder genaue ID der UIA-Definition.
    #[arg(value_name = "NAME|ID", value_hint = ValueHint::Other)]
    pub target: String,
    /// Legt diese private Datei an, statt das TOML auszugeben. Eine
    /// vorhandene Datei wird nie ersetzt.
    #[arg(short = 'o', long = "output", value_name = "PFAD", value_hint = ValueHint::FilePath)]
    pub output: Option<PathBuf>,
}

/// Argumente von `harw agent uia-import`.
#[derive(Debug, Clone, clap::Args)]
pub struct UiaImportArgs {
    /// Mit `uia-export` oder in der App geschriebene Persona-Datei.
    #[arg(value_name = "DATEI", value_hint = ValueHint::FilePath)]
    pub file: PathBuf,
    /// Name der neuen UIA (Vorgabe: der Name aus der Datei).
    #[arg(long, value_name = "NAME", value_hint = ValueHint::Other)]
    pub name: Option<String>,
    /// Legt genau die Datei mit dieser Prüfsumme aus der Vorschau an.
    #[arg(long, value_name = "DIGEST", value_hint = ValueHint::Other)]
    pub confirm: Option<String>,
}

/// Wählt ein internes Onion-Ziel und die eigene Standalone-Laufzeitfreigabe.
#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, clap::Args)]
pub struct AgentToolRemoteArgs {
    /// Private JSON-Datei mit dem vom Zielbetreiber bestätigten internen Pin.
    #[arg(long, value_hint = ValueHint::FilePath)]
    pub internal_profile: PathBuf,
    /// Name des getrennten Dienstschlüssels im lokalen AuthHub.
    #[arg(long)]
    pub caller_node: String,
    /// Privat bereitgestellter Laufzeitnachweis aus der Freigabe.
    #[arg(long, value_hint = ValueHint::FilePath)]
    pub runtime_proof: PathBuf,
    #[arg(long)]
    pub runtime_instance: String,
    #[arg(long)]
    pub tenant: String,
    #[arg(long)]
    pub session: String,
    #[arg(long)]
    pub workspace: String,
}

/// Lokale Verwaltung eines exakt gebundenen Agentenlaufes.
#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, Subcommand)]
pub enum ToolGrantAction {
    /// Zeigt die von der Zielverbindung bestätigten Werkzeuge und den Geltungsbereich.
    List(AgentToolRemoteArgs),
    /// Ruft ein freigegebenes lesendes Werkzeug im ausgewählten Export auf.
    Run {
        #[command(flatten)]
        target: AgentToolRemoteArgs,
        #[arg(long, value_parser = ["fs.read", "fs.list"])]
        tool: String,
        #[arg(long)]
        path: String,
    },
    /// Erzeugt eine private Laufzeitberechtigung für einen vorgegebenen Agentenschlüssel.
    Issue {
        #[arg(long)]
        node: String,
        #[arg(long, value_hint = ValueHint::FilePath)]
        public_key: PathBuf,
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        session: String,
        #[arg(long)]
        workspace: String,
        #[arg(long, default_value_t = 900, value_parser = clap::value_parser!(u64).range(1..=3600))]
        ttl_secs: u64,
        #[arg(long, required = true, value_parser = ["fs.read", "fs.list"])]
        tool: Vec<String>,
    },
    /// Widerruft die Werkzeugfreigabe eines Agentenknotens.
    Revoke {
        #[arg(long)]
        node: String,
    },
}

#[cfg(test)]
mod memory_context_args {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Probe {
        #[command(subcommand)]
        action: AgentAction,
    }

    #[test]
    fn memory_context_preflight_requires_role_release_layout_target_and_no_build_flag() {
        let release = "12".repeat(32);
        let layout = "ab".repeat(32);
        let args = ["harw", "check-memory-context", "fixture", "--role", "dream",
            "--release", &release, "--layout", &layout, "--target", "fixture-target"];
        let parsed = Probe::try_parse_from(args).unwrap();
        assert!(matches!(parsed.action, AgentAction::CheckMemoryContext { role, release: r, layout: l, .. }
            if role == "dream" && r == release && l == layout));
        for skip in [3,5,7,9] {
            let mut incomplete = args.to_vec();
            incomplete.drain(skip..skip+2);
            assert!(Probe::try_parse_from(incomplete).is_err());
        }
        let mut wrong = args;
        wrong[4] = "work";
        assert!(Probe::try_parse_from(wrong).is_err());
        let mut native = args.to_vec();
        native.push("--native");
        assert!(Probe::try_parse_from(native).is_err());
    }
}

#[cfg(test)]
mod command_evidence_cli_tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cue {
        #[command(subcommand)]
        action:AgentAction,
    }

    #[test]
    fn command_evidence_needs_independent_release_partition_and_explicit_source() {
        let release="a".repeat(64);
        let partition="b".repeat(64);
        let parsed=Cue::try_parse_from(["harw","prepare-command-evidence","input",
            "--release",&release,"--partition",&partition,"--target","x86_64-unknown-linux-gnu",
            "--home-name","encoder","--harw-src","src"]).unwrap();
        assert!(matches!(parsed.action,AgentAction::PrepareCommandEvidence { output:None,.. }));
        assert!(Cue::try_parse_from(["harw","prepare-command-evidence","input",
            "--release",&release,"--target","x86_64-unknown-linux-gnu",
            "--home-name","encoder","--harw-src","src"]).is_err());
        assert!(Cue::try_parse_from(["harw","prepare-command-evidence","input",
            "--release",&release,"--partition",&partition,"--target","x86_64-unknown-linux-gnu",
            "--home-name","encoder"]).is_err());
        assert!(Cue::try_parse_from(["harw","prepare-command-evidence","input",
            "--release","missing","--partition",&partition,"--target","x86_64-unknown-linux-gnu",
            "--home-name","encoder","--harw-src","src"]).is_err());
    }
}

#[cfg(test)]
mod local_history_cli_tests {
    use super::*;
    use clap::Parser;
    #[derive(Parser)]
    struct Cue {
        #[command(subcommand)]
        action:AgentAction,
    }
    #[test]
    fn history_requires_explicit_purpose_release_and_checkout() {
        let release="a".repeat(64);let partition="b".repeat(64);
        for kind in ["goal","plan","job"] {
            let parsed=Cue::try_parse_from(["harw","prepare-local-history","input","--kind",kind,
                "--release",&release,"--partition",&partition,"--target","x86_64-unknown-linux-gnu",
                "--home-name","history","--harw-src","src"]).unwrap();
            assert!(matches!(parsed.action,AgentAction::PrepareLocalHistory {kind:actual,output:None,..} if actual==kind));
        }
        assert!(Cue::try_parse_from(["harw","prepare-local-history","input",
            "--release",&release,"--partition",&partition,"--target","x86_64-unknown-linux-gnu",
            "--home-name","history","--harw-src","src"]).is_err());
        assert!(Cue::try_parse_from(["harw","prepare-local-history","input","--kind","memory",
            "--release",&release,"--partition",&partition,"--target","x86_64-unknown-linux-gnu",
            "--home-name","history","--harw-src","src"]).is_err());
        assert!(Cue::try_parse_from(["harw","prepare-local-history","input","--kind","job",
            "--release",&release,"--partition",&partition,"--target","x86_64-unknown-linux-gnu",
            "--home-name","history"]).is_err());
    }
}
