//! Grammatik von `harw uia`: UIAs verwalten.

use clap::Subcommand;

#[cfg(all(target_os = "linux", feature = "onion"))]
fn context_session_id(id: &str) -> Result<String, String> {
    harw_protocol::endpoint::context::valid_session(id)
        .then(|| id.to_owned())
        .ok_or_else(|| "Ungültige Sitzungskennung.".to_owned())
}

/// Aktionen des `harw uia`-Subcommands.
#[derive(Debug, Subcommand)]
pub enum UiaAction {
    /// Listet installierte lokale UIA-Definitionen für das aktive Profil.
    List {
        /// Prüft zusätzlich die gespeicherte Einrichtung für ein Mitgliedsgerät am Gateway.
        #[cfg(all(target_os = "linux", feature = "onion"))]
        #[arg(long, value_name = "DEVICE")]
        device: Option<String>,
        /// Zeigt nur für diese Instanz Modellbindung, Geräterechte und Ablauf der Freigabe.
        #[cfg(all(target_os = "linux", feature = "onion"))]
        #[arg(long, requires = "device", value_name = "INSTANCE")]
        instance: Option<String>,
    },
    /// Listet die für dieses Gerät freigegebenen persönlichen UIAs am Onion-Host.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Discover {
        /// Eingerichteter Host-Alias wie bei `harw attach --host`.
        #[arg(long, value_name = "ALIAS")]
        host: String,
    },
    /// Öffnet eine namentlich gewählte persönliche UIA am eingerichteten Onion-Host.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Chat(crate::attach_cmd::hosted::personal::ChatArgs),
    /// Prüft und bestätigt das private PNG-Profilbild einer persönlichen UIA.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Avatar(crate::personal_uia_avatar::Args),
    /// Gibt einen einmaligen Code für die persönliche Web-UIA dieses Geräts aus.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    WebLogin {
        /// Derselbe eingerichtete Onion-Alias wie bei `harw uia discover`.
        #[arg(long, value_name = "ALIAS")]
        host: String,
        /// Exakter HTTPS-Ursprung der eigenen Weboberfläche ohne Pfad.
        #[arg(long, value_name = "HTTPS_ORIGIN")]
        origin: String,
        /// Bestätigt genau die angezeigte Änderung der angemeldeten Sitzung.
        #[arg(long, value_name = "REVIEW")]
        step_up: Option<String>,
        /// Beschränkt diesen Code auf die separat freigegebenen Kontextzähler einer Sitzung.
        #[arg(long, value_name = "ID", conflicts_with = "step_up", value_parser = context_session_id)]
        context_session: Option<String>,
    },
    /// Zeigt die für die gewählte UIA und den Zweck verfügbaren Werkzeuge.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Capabilities {
        #[arg(long)]
        device: String,
        #[arg(long)]
        instance: Option<String>,
        #[arg(long, value_enum, default_value_t)]
        purpose: crate::personal_uia_capabilities::Purpose,
        /// Zeigt auch die gesondert bestätigungspflichtige Stoppfunktion für den Zweck work.
        #[arg(long)]
        allow_reviewed_stop: bool,
    },
    /// Öffnet eine separate interaktive Arbeitssitzung mit lokalen Freigaben.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Work {
        #[arg(long)]
        device: String,
        #[arg(long)]
        instance: Option<String>,
        /// Exportiert die exakte Aktivitätsreferenz eines freigegebenen WorkDriver-Jobs.
        #[arg(long, value_name = "WORK_ID")]
        export_activity: Option<String>,
        /// Erlaubt Rückfragen zum Stoppen eigener WorkDriver-Aufträge für diese Sitzung.
        /// Jeder Stopp braucht eine aktuelle Statusprüfung und die lokale Bestätigung.
        #[arg(long, conflicts_with = "export_activity", requires = "instance")]
        allow_reviewed_stop: bool,
    },
    /// Zeigt den gespeicherten Status bekannter Aufträge einer persönlichen UIA.
    /// Im ursprünglichen Arbeitsverzeichnis mit dem Ursprungsgerät ausführen.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Workbench {
        #[arg(long)]
        device: String,
        #[arg(long)]
        instance: String,
        /// Eine bis acht verschiedene Auftrags-IDs. Pro ID einmal angeben.
        #[arg(long, required = true, value_name = "WORK_ID")]
        work_id: Vec<String>,
    },
    /// Prüft oder ändert den Betriebszustand einer persönlichen UIA.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Lifecycle(crate::personal_uia_lifecycle::LifecycleArgs),
    /// Verwaltet persönliche Notizen, Erinnerungen und freigegebene Recherchen.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Notebook(crate::personal_uia_workbench::NotebookArgs),
    /// Verwaltet freiwillige Kontaktaufnahme und den persönlichen Posteingang.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Outreach(crate::personal_uia_outreach::UiaOutreachArgs),
    /// Verwaltet explizite, zeitlich begrenzte Freigaben einzelner Erinnerungen.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Memory(crate::personal_uia_memory::MemoryArgs),
    /// Verwaltet die ausdrückliche Persona-Offenlegung für dieses Gerät.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Persona(crate::personal_uia_memory::PersonaArgs),
    /// Prüft und startet einen bestätigten Auftrag oder liest dessen Beleg erneut.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    CyclePersonal(crate::personal_uia_cycle::UiaCycleArgs),
    /// Verwaltet begrenzte Beiträge einzeln ausgewählter persönlicher UIAs.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Team(crate::personal_uia_team::UiaTeamArgs),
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
    /// Erteilt einem ausgewählten Gerät eine widerrufbare Personal-UIA-Freigabe.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    GrantPersonal {
        #[arg(long)]
        device: String,
        /// Exakte Personal-UIA-Instanz-ID bei mehreren Instanzen.
        #[arg(long)]
        instance: Option<String>,
        /// Ende der Freigabe als RFC-3339-Zeitstempel, höchstens 24 Stunden ab jetzt.
        #[arg(
            long,
            required_unless_present = "until_revoked",
            conflicts_with = "until_revoked"
        )]
        expires_at: Option<String>,
        /// Auswahl, Gesprächsverlauf und Senden für ein Owner-Gerät bis zum Widerruf.
        #[arg(
            long,
            requires_all = ["instance", "read_conversation", "send_messages"],
            conflicts_with_all = ["observe_activity", "delegate_tasks", "read_persona_revision", "configure", "manage_lifecycle"]
        )]
        until_revoked: bool,
        /// Schließt den lesenden Zugriff auf den Gesprächsverlauf ein.
        #[arg(long)]
        read_conversation: bool,
        /// Erlaubt Nachrichten über die bestätigte Modellroute.
        #[arg(long, requires = "read_conversation")]
        send_messages: bool,
        /// Erlaubt einen begrenzten Statusabruf für bekannte Hintergrundaufgaben.
        #[arg(long)]
        observe_activity: bool,
        /// Erlaubt einem Owner-Gerät mit approve nur den Start vorab freigegebener,
        /// rein lesender Intent Cycles.
        #[arg(long, requires_all = ["read_conversation", "send_messages", "observe_activity"])]
        delegate_tasks: bool,
        /// Erlaubt diesem Gerät, den Anzeigenamen und die Persona-Revisionsnummer
        /// abzurufen. Die Freigabe der Persona für das Modell erfolgt getrennt.
        #[arg(long)]
        read_persona_revision: bool,
        /// Erlaubt einem Owner-Gerät mit approve die Einsicht und Auswahl exakt
        /// geprüfter Modelle und Denkstufen für diese Instanz.
        #[arg(long, requires_all = ["instance", "read_conversation", "send_messages"])]
        configure: bool,
        /// Erlaubt einem Owner-Gerät mit approve das Pausieren und Fortsetzen dieser UIA.
        #[arg(long, requires = "instance", conflicts_with = "until_revoked")]
        manage_lifecycle: bool,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Widerruft die UIA-Ansicht für ein ausgewähltes Gerät.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    RevokePersonal {
        #[arg(long)]
        device: String,
        #[arg(long)]
        instance: Option<String>,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Gibt die Referenzdatei für ein Gerät mit aktueller UIA-Ansichtsfreigabe aus.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    ExportPersonalReference {
        #[arg(long)]
        device: String,
        #[arg(long)]
        instance: Option<String>,
    },
    /// Prüft oder speichert die Modellroute für die provisionierte Personal UIA.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    ConfigurePersonalModel {
        #[arg(long)]
        device: String,
        #[arg(long)]
        instance: Option<String>,
        #[command(flatten)]
        selection: crate::personal_uia_model::RouteArgs,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Richtet interaktiv eine neue UIA ein (Name, Persönlichkeit,
    /// Nutzerkontext), zeigt eine Vorschau, fragt Bestätigung ab und
    /// aktiviert die neue UIA anschließend als
    /// `active_uia_definition` im aktiven Profil.
    #[command(hide = true)]
    New,
}

impl UiaAction {
    pub(crate) fn uses_own_configuration_flow(&self) -> bool {
        match self {
            Self::List { .. } => true,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            Self::Discover { .. }
            | Self::Chat(_)
            | Self::Avatar(_)
            | Self::WebLogin { .. }
            | Self::ProvisionPersonal { .. }
            | Self::Capabilities { .. }
            | Self::Work { .. }
            | Self::Workbench { .. }
            | Self::Lifecycle(_)
            | Self::Notebook(_)
            | Self::Outreach(_)
            | Self::Memory(_)
            | Self::Persona(_)
            | Self::CyclePersonal(_)
            | Self::Team(_)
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
    fn personal_uia_list_requires_device_for_instance_details() -> TestResult {
        let args = ["harw", "uia", "list", "--instance", "test-personal-uia"];
        assert!(Cli::try_parse_from(args).is_err());
        let cli = Cli::try_parse_from(args.into_iter().chain(["--device", "phone", "--json"]))
            .map_err(ctx("explicit personal UIA instance details"))?;
        assert!(cli.global.json);
        assert!(matches!(
            cli.command,
            Some(crate::cli::Command::Uia {
                action: super::UiaAction::List {
                    device: Some(device),
                    instance: Some(instance),
                }
            }) if device == "phone" && instance == "test-personal-uia"
        ));
        Ok(())
    }

    #[test]
    fn personal_uia_delegation_requires_read_send_and_activity_opt_in() -> TestResult {
        let base = [
            "harw",
            "uia",
            "grant-personal",
            "--device",
            "test-device",
            "--expires-at",
            "2027-01-01T10:00:00Z",
        ];
        let prerequisites = [
            "--read-conversation",
            "--send-messages",
            "--observe-activity",
        ];
        for missing in prerequisites {
            let args = base
                .into_iter()
                .chain(["--delegate-tasks"])
                .chain(prerequisites.into_iter().filter(|flag| *flag != missing));
            assert!(Cli::try_parse_from(args).is_err());
        }
        for enabled in [false, true] {
            let args = base
                .into_iter()
                .chain(prerequisites)
                .chain(enabled.then_some("--delegate-tasks"));
            let cli = Cli::try_parse_from(args).map_err(ctx("parse task grant"))?;
            assert!(matches!(
                cli.command,
                Some(crate::cli::Command::Uia {
                    action: super::UiaAction::GrantPersonal {
                        read_conversation: true,
                        send_messages: true,
                        observe_activity: true,
                        delegate_tasks,
                        ..
                    }
                }) if delegate_tasks == enabled
            ));
        }
        Ok(())
    }

    #[test]
    fn personal_uia_persona_revision_is_an_explicit_read_only_option() -> TestResult {
        let base = [
            "harw",
            "uia",
            "grant-personal",
            "--device",
            "test-device",
            "--expires-at",
            "2027-01-01T10:00:00Z",
        ];
        for enabled in [false, true] {
            let args = base
                .into_iter()
                .chain(enabled.then_some("--read-persona-revision"));
            let cli = Cli::try_parse_from(args).map_err(ctx("parse persona revision grant"))?;
            assert!(matches!(
                cli.command,
                Some(crate::cli::Command::Uia {
                    action: super::UiaAction::GrantPersonal {
                        read_conversation: false,
                        send_messages: false,
                        observe_activity: false,
                        delegate_tasks: false,
                        read_persona_revision,
                        ..
                    }
                }) if read_persona_revision == enabled
            ));
        }
        for flag in ["--send-messages", "--delegate-tasks"] {
            let args = base.into_iter().chain(["--read-persona-revision", flag]);
            assert!(Cli::try_parse_from(args).is_err());
        }
        Ok(())
    }

    #[test]
    fn owner_chat_requires_one_explicit_lifetime_and_exact_chat_rights() -> TestResult {
        let base = ["harw", "uia", "grant-personal", "--device", "phone"];
        let chat = [
            "--instance",
            "studio",
            "--read-conversation",
            "--send-messages",
        ];
        let args = base.into_iter().chain(chat);
        assert!(Cli::try_parse_from(args.clone()).is_err());
        let complete = args.chain(["--until-revoked"]);
        let cli = Cli::try_parse_from(complete.clone()).map_err(ctx("owner chat"))?;
        assert!(matches!(
            cli.command,
            Some(crate::cli::Command::Uia {
                action: super::UiaAction::GrantPersonal {
                    expires_at: None,
                    until_revoked: true,
                    ..
                }
            })
        ));
        assert!(
            Cli::try_parse_from(
                complete
                    .clone()
                    .chain(["--expires-at", "2027-01-01T10:00:00Z",])
            )
            .is_err()
        );
        for extra in [
            "--observe-activity",
            "--read-persona-revision",
            "--delegate-tasks",
        ] {
            assert!(Cli::try_parse_from(complete.clone().chain([extra])).is_err());
        }
        let indefinite = base.into_iter().chain(["--until-revoked"]);
        for incomplete in [&chat[2..], &chat[..3], &chat[..2]] {
            assert!(
                Cli::try_parse_from(indefinite.clone().chain(incomplete.iter().copied())).is_err()
            );
        }
        Ok(())
    }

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
        Cli::try_parse_from(args.into_iter().chain([
            "--read-conversation",
            "--instance",
            "test-personal-uia",
        ]))
        .map_err(ctx("explicit read and send grant"))?;
        Ok(())
    }
}
