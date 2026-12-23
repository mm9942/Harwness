//! Grammatik von `harw project`: Projekt-Freigabe (Trust), Anlegen und
//! Projekt-Gedächtnis.

use std::path::PathBuf;

use clap::{Subcommand, ValueEnum, ValueHint};

use super::values::OnOff;

/// Aktionen des `harw project`-Subcommands.
///
/// Ohne `path` bzw. `--project` wirkt jede Aktion auf das aktuelle
/// Arbeitsverzeichnis (siehe `crate::project_trust`).
#[derive(Debug, Subcommand)]
pub enum ProjectAction {
    /// Gibt das Projekt frei (bzw. erneuert die Freigabe).
    Trust {
        /// Projekt-Root; ohne Angabe das aktuelle Arbeitsverzeichnis.
        #[arg(value_name = "DIR", value_hint = ValueHint::DirPath)]
        path: Option<PathBuf>,
    },
    /// Entzieht die Freigabe für das Projekt.
    Untrust {
        /// Projekt-Root; ohne Angabe das aktuelle Arbeitsverzeichnis.
        #[arg(value_name = "DIR", value_hint = ValueHint::DirPath)]
        path: Option<PathBuf>,
    },
    /// Zeigt den Vertrauensstatus des Projekts.
    Status {
        /// Projekt-Root; ohne Angabe das aktuelle Arbeitsverzeichnis.
        #[arg(value_name = "DIR", value_hint = ValueHint::DirPath)]
        path: Option<PathBuf>,
    },
    /// Legt ein Projekt an, mit normalem oder eigenem Gedächtnis.
    ///
    /// Ohne `--own-memory` fließt neues Wissen wie gewohnt ins normale
    /// Gedächtnis. Ein eigenes Gedächtnis gibt es nur für einen Ordner, den
    /// Harwness noch nicht kennt; ein bestehendes Projekt wird nie umgewandelt.
    New {
        /// Projektordner; ohne Angabe das aktuelle Arbeitsverzeichnis. Fehlt er,
        /// wird genau diese eine Ebene angelegt.
        #[arg(value_name = "DIR", value_hint = ValueHint::DirPath)]
        path: Option<PathBuf>,
        /// Anzeigename; ohne Angabe der Name des Ordners.
        #[arg(long, value_name = "NAME", value_hint = ValueHint::Other)]
        name: Option<String>,
        /// Eigenes, getrenntes Gedächtnis: neues Wissen bleibt in diesem Projekt.
        #[arg(long)]
        own_memory: bool,
        /// Das Projekt darf allgemeines Gedächtnis lesen (mit Rückfrage).
        #[arg(long, requires = "own_memory")]
        read_general: bool,
        /// Das Projekt darf Wissen anderer Projekte lesen (mit Rückfrage).
        #[arg(long, requires = "own_memory")]
        read_projects: bool,
        /// Andere Projekte dürfen dieses Projekt lesen (mit Rückfrage).
        #[arg(long, requires = "own_memory")]
        release: bool,
    },
    /// Zeigt und verwaltet das Gedächtnis eines Projekts.
    Memory {
        /// Auszuführende Aktion.
        #[command(subcommand)]
        action: ProjectMemoryAction,
    },
}

/// Aktionen von `harw project memory`.
///
/// `--project` nimmt einen Ordner, den genauen Projektnamen oder die
/// Projekt-ID; ohne Angabe gilt das aktuelle Arbeitsverzeichnis.
#[derive(Debug, Subcommand)]
pub enum ProjectMemoryAction {
    /// Zeigt Gedächtnis, Schalter und ausgewählte Quellen eines Projekts.
    Show {
        /// Ordner, genauer Name oder ID des Projekts.
        #[arg(long, value_name = "PROJEKT", value_hint = ValueHint::DirPath)]
        project: Option<String>,
    },
    /// Ändert, was ein Projekt mit eigenem Gedächtnis zusätzlich lesen darf.
    Set {
        /// Ordner, genauer Name oder ID des Projekts.
        #[arg(long, value_name = "PROJEKT", value_hint = ValueHint::DirPath)]
        project: Option<String>,
        /// Allgemeines Gedächtnis lesen (`on` fragt nach).
        #[arg(long, value_enum, value_name = "on|off")]
        read_general: Option<OnOff>,
        /// Auch ältere Einträge unbekannter Herkunft lesen (`on` fragt nach).
        #[arg(long, value_enum, value_name = "on|off")]
        include_unknown_origin: Option<OnOff>,
        /// Wissen anderer Projekte lesen (`on` fragt nach).
        #[arg(long, value_enum, value_name = "on|off")]
        read_projects: Option<OnOff>,
    },
    /// Wählt ein freigegebenes Projekt als Quelle aus; ohne QUELLE eine Liste.
    Select {
        /// Genauer Name oder ID des freigegebenen Projekts.
        #[arg(value_name = "QUELLE", value_hint = ValueHint::Other)]
        source: Option<String>,
        /// Entfernt die Quelle aus der Auswahl.
        #[arg(long, requires = "source")]
        remove: bool,
        /// Ordner, genauer Name oder ID des lesenden Projekts.
        #[arg(long, value_name = "PROJEKT", value_hint = ValueHint::DirPath)]
        project: Option<String>,
    },
    /// Erlaubt anderen Projekten, dieses getrennte Projekt zu lesen, oder beendet das.
    Release {
        /// `on` (mit Rückfrage) oder `off` (gilt sofort).
        #[arg(value_enum)]
        state: OnOff,
        /// Ordner, genauer Name oder ID des Projekts.
        #[arg(long, value_name = "PROJEKT", value_hint = ValueHint::DirPath)]
        project: Option<String>,
    },
    /// Verknüpft ein verschobenes Projekt mit seinem neuen Ordner oder ordnet
    /// einen gesperrten Unterordner zu.
    Relink {
        /// Neuer Ordner; ohne Angabe das aktuelle Arbeitsverzeichnis.
        #[arg(value_name = "DIR", value_hint = ValueHint::DirPath)]
        path: Option<PathBuf>,
        /// Ordner, genauer Name oder ID des Projekts; ohne Angabe nennt es die
        /// Kennzeichnung im neuen Ordner.
        #[arg(long, value_name = "PROJEKT", value_hint = ValueHint::DirPath)]
        project: Option<String>,
        /// Was der Ordner ist.
        #[arg(
            long = "as",
            value_enum,
            value_name = "ART",
            default_value_t = ProjectFolderChoice::Moved
        )]
        folder_is: ProjectFolderChoice,
    },
    /// Löscht das eigene Gedächtnis der aktiven UIA in einem Projekt endgültig.
    Delete {
        /// Ordner, genauer Name oder ID des Projekts.
        #[arg(long, value_name = "PROJEKT", value_hint = ValueHint::DirPath)]
        project: Option<String>,
        /// Löscht auch die Chats dieser UIA in dem Projekt.
        #[arg(long)]
        with_chats: bool,
    },
}

/// Was der Ordner von `harw project memory relink` ist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProjectFolderChoice {
    /// Der neue Ort des verschobenen Projekts.
    Moved,
    /// Ein Unterordner, der zum getrennten Projekt um ihn herum gehört.
    PartOf,
    /// Ein Unterordner, der ein eigenes, gewöhnliches Projekt ist.
    Separate,
}
