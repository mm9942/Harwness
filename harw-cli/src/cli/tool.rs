//! Grammatik von `harw tool` (PL-97 B2, PL-88): der Werkzeug-Index von der
//! Kommandozeile aus — dieselben Daten wie das Modell-Werkzeug `tool.index`.

use clap::{Subcommand, ValueHint};
#[cfg(all(unix, feature = "onion-agent-tools-client"))]
use std::path::PathBuf;

/// Aktionen des `harw tool`-Subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum ToolAction {
    /// Listet die Werkzeugfamilien mit ihrer Werkzeuganzahl; mit FAMILY je
    /// Werkzeug der Familie eine Zeile mit Fähigkeitsklasse, erstem Satz der
    /// Beschreibung, verknüpftem Skill und den Profilen, die es registrieren.
    List {
        /// Werkzeugfamilie: der Namenspräfix vor dem ersten `.` (z. B. `fs`,
        /// `git`, `dod`); Namen ohne `.` gehören zu `core`.
        #[arg(value_name = "FAMILY", value_hint = ValueHint::Other)]
        family: Option<String>,
    },
    /// Zeigt ein Werkzeug: Familie, Provider, Fähigkeitsklasse, Profile,
    /// verknüpften Skill, Freigabeverhalten, die vollständige Beschreibung und
    /// die Parameter.
    Describe {
        /// Vollständiger Werkzeugname, z. B. `fs.read` oder `dod.findings`.
        #[arg(value_name = "NAME", value_hint = ValueHint::Other)]
        name: String,
    },
    /// Liest einen explizit ausgewählten Remote-Workspace über den Agenten-Zugang.
    #[cfg(all(unix, feature = "onion-agent-tools-client"))]
    Remote {
        #[command(subcommand)]
        action: RemoteToolAction,
    },
}

#[cfg(all(unix, feature = "onion-agent-tools-client"))]
#[derive(Debug, Clone, Subcommand)]
pub enum RemoteToolAction {
    /// Zeigt die Werkzeuge, die für diese Sitzung freigegeben sind.
    List {
        #[command(flatten)]
        workspace: RemoteWorkspaceArgs,
    },
    /// Liest eine Datei relativ zum Remote-Workspace.
    Read {
        #[command(flatten)]
        workspace: RemoteWorkspaceArgs,
        #[arg(value_name = "PFAD", value_hint = ValueHint::Other)]
        path: String,
    },
    /// Listet ein Verzeichnis relativ zum Remote-Workspace.
    ListDir {
        #[command(flatten)]
        workspace: RemoteWorkspaceArgs,
        #[arg(value_name = "PFAD", default_value = ".", value_hint = ValueHint::Other)]
        path: String,
    },
}

#[cfg(all(unix, feature = "onion-agent-tools-client"))]
#[derive(Debug, Clone, clap::Args)]
pub struct RemoteWorkspaceArgs {
    /// Private TOML-Datei mit den Node-Pins und der exakten Sitzung.
    #[arg(long, value_name = "DATEI", value_hint = ValueHint::FilePath)]
    pub target: PathBuf,
}
