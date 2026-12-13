//! Grammatik von `harw uia`: UIAs verwalten.

use clap::Subcommand;

/// Aktionen des `harw uia`-Subcommands.
#[derive(Debug, Subcommand)]
pub enum UiaAction {
    /// Listet installierte lokale UIA-Definitionen für das aktive Profil.
    List,
    /// Prüft oder hinterlegt die eigene persönliche UIA am ausgewählten Gateway.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    ProvisionPersonal {
        /// Installierte UIA-Definitions-ID.
        #[arg(long = "definition")]
        definition_id: String,
        /// Exakte Geräte-ID aus der aktuellen Mitgliedschaft.
        #[arg(long = "device")]
        owner_device: String,
        /// Bestätigungscode aus der Vorschau.
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Gewährt einem ausgewählten Gerät vorübergehend Zugriff auf die UIA-Ansicht.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    GrantPersonal {
        #[arg(long)]
        device: String,
        /// Ende der Freigabe als RFC-3339-Zeitstempel.
        #[arg(long)]
        expires_at: String,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Widerruft die UIA-Ansicht für ein ausgewähltes Gerät.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    RevokePersonal {
        #[arg(long)]
        device: String,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Gibt die Referenzdatei für ein Gerät mit aktueller UIA-Ansichtsfreigabe aus.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    ExportPersonalReference {
        #[arg(long)]
        device: String,
    },
    /// Richtet interaktiv eine neue UIA ein (Name, Persönlichkeit,
    /// Nutzerkontext), zeigt eine Vorschau, fragt Bestätigung ab und
    /// aktiviert die neue UIA anschließend als
    /// `active_uia_definition` im aktiven Profil.
    New,
}

impl UiaAction {
    pub(crate) fn uses_own_configuration_flow(&self) -> bool {
        match self {
            Self::List => true,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            Self::ProvisionPersonal { .. }
            | Self::GrantPersonal { .. }
            | Self::RevokePersonal { .. }
            | Self::ExportPersonalReference { .. } => true,
            Self::New => false,
        }
    }
}
