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
        /// Schließt den lesenden Zugriff auf den Gesprächsverlauf ein.
        #[arg(long)]
        read_conversation: bool,
        /// Erlaubt Nachrichten über die bestätigte Modellroute.
        #[arg(long, requires = "read_conversation")]
        send_messages: bool,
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
    /// Prüft oder speichert die Modellroute für die provisionierte Personal UIA.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    ConfigurePersonalModel {
        #[arg(long)]
        device: String,
        #[arg(long)]
        provider_id: String,
        #[arg(long)]
        model_id: String,
        #[arg(long)]
        confirm: Option<String>,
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
            | Self::ExportPersonalReference { .. }
            | Self::ConfigurePersonalModel { .. } => true,
            Self::New => false,
        }
    }
}

#[cfg(all(test, target_os = "linux", feature = "onion"))]
mod tests {
    use clap::Parser;

    use crate::{
        cli::Cli,
        test_support::{TestResult, ctx},
    };

    #[test]
    fn personal_uia_send_requires_an_explicit_read_grant() -> TestResult {
        let args = [
            "harw",
            "uia",
            "grant-personal",
            "--device",
            "test-device",
            "--expires-at",
            "2027-01-01T10:00:00Z",
            "--send-messages",
        ];
        assert!(Cli::try_parse_from(args).is_err());
        Cli::try_parse_from(args.into_iter().chain(["--read-conversation"]))
            .map_err(ctx("explicit read and send grant"))?;
        Ok(())
    }
}
