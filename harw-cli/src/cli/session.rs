//! Grammatik von `harw session`: gespeicherte Sitzungen auflisten, anzeigen,
//! fortsetzen und alten Sitzungen ein Projekt zuordnen. `list --host` fragt
//! stattdessen einen entfernten Host.

use clap::{Subcommand, ValueHint};

use super::BackfillProjectsArgs;

/// Aktionen des `harw session`-Subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum SessionAction {
    /// Gibt ausschließlich die ausgewählten Statuszähler für die aktive Gerätesitzung frei.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    AllowPlanStatus {
        /// Exakte ID der vom Gerät erstellten Sitzung.
        #[arg(long)]
        session: String,
        /// Eingetragenes Owner-Gerät.
        #[arg(long)]
        device: String,
        /// Kanonische lokale Projektwurzel für diese Sitzung.
        #[arg(long, value_hint = ValueHint::DirPath)]
        workspace: std::path::PathBuf,
        /// Genau ein Ziel in diesem Projekt und Mandanten.
        #[arg(long, required_unless_present = "plan")]
        goal: Option<String>,
        /// Genau ein Plan in diesem Projekt und Mandanten.
        #[arg(long, required_unless_present = "goal")]
        plan: Option<String>,
        /// Maximale Laufzeit der Freigabe im Vordergrund.
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u16).range(1..=60))]
        seconds: u16,
    },
    /// Listet die gespeicherten Sitzungen des aktuellen Projekts oder eines entfernten Hosts auf.
    List {
        /// Sitzungen aller Projekte statt nur des aktuellen anzeigen.
        #[arg(long)]
        all: bool,
        /// Für dieses Gerät freigegebene Sitzungen eines entfernten Hosts anzeigen,
        /// ausgewählt über seinen eingerichteten Host-Alias.
        #[arg(
            long,
            alias = "device",
            value_name = "ALIAS",
            value_hint = ValueHint::Other,
            conflicts_with = "all"
        )]
        host: Option<String>,
    },
    /// Zeigt Details zu einer Sitzung an.
    Show {
        /// Sitzungs-ID.
        #[arg(value_hint = ValueHint::Other)]
        id: String,
    },
    /// Setzt eine Sitzung im interaktiven Chat fort.
    Resume {
        /// Sitzungs-ID.
        #[arg(value_hint = ValueHint::Other)]
        id: String,
    },
    /// Ordnet alten Sitzungen ohne Projekt einmalig ihr erkennbares Projekt zu.
    BackfillProjects(BackfillProjectsArgs),
}
