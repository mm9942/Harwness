//! Grammatik von `harw uia`: UIAs verwalten.

use clap::Subcommand;

#[cfg(all(target_os = "linux", feature = "onion"))]
fn context_session_id(id: &str) -> Result<String, String> {
    harw_protocol::endpoint::context::valid_session(id)
        .then(|| id.to_owned())
        .ok_or_else(|| "Ungültige Sitzungskennung.".to_owned())
}

/// Was ein Gerät mit den gewählten Sitzungen darf. Keines dieser Rechte
/// schließt ein anderes ein. Nur `steer` und `cancel` greifen in eine Sitzung ein.
#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum SessionAccessArg {
    /// Name, Status und Zeiten.
    Observe,
    /// Der Gesprächsverlauf, ohne Werkzeuge, Dateien und Denkschritte.
    History,
    /// Laufend mitverfolgen. Ohne `history` nur der Status.
    Follow,
    /// Hinweise auf offene Freigaben, ohne sie beantworten zu können.
    ApprovalNotices,
    /// Eine Anweisung in den Chat schicken. Sie läuft mit den Rechten dieses Chats. Nur für
    /// einzeln gewählte Sitzungen.
    Steer,
    /// Die laufende Antwort des Chats beenden. Nur für einzeln gewählte Sitzungen.
    Cancel,
}

#[cfg(all(target_os = "linux", feature = "onion"))]
impl From<SessionAccessArg> for harw_protocol::uia::AssistantSessionRight {
    fn from(access: SessionAccessArg) -> Self {
        match access {
            SessionAccessArg::Observe => Self::ObserveMetadata,
            SessionAccessArg::History => Self::ReadHistory,
            SessionAccessArg::Follow => Self::Follow,
            SessionAccessArg::ApprovalNotices => Self::ApprovalNotices,
            SessionAccessArg::Steer => Self::Steer,
            SessionAccessArg::Cancel => Self::Cancel,
        }
    }
}

/// Liest eine Freigabedauer wie `12h` oder `30d` als Sekunden.
#[cfg(all(target_os = "linux", feature = "onion"))]
fn parse_grant_duration(value: &str) -> Result<u32, String> {
    use harw_protocol::device_access::{MAX_TERM_SECS, MIN_TERM_SECS};

    let (count, unit) = match (value.strip_suffix('h'), value.strip_suffix('d')) {
        (Some(count), _) => (count, 3600),
        (_, Some(count)) => (count, 86_400),
        _ => ("", 0),
    };
    Some(count)
        .filter(|count| count.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|count| count.parse::<u32>().ok())
        .and_then(|count| count.checked_mul(unit))
        .filter(|seconds| (MIN_TERM_SECS..=MAX_TERM_SECS).contains(seconds))
        .ok_or_else(|| "Gib eine Dauer von 1h bis 366d an, zum Beispiel 12h oder 30d.".to_owned())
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
    /// Öffnet eine persönliche UIA am eingerichteten Onion-Host (--host) oder das
    /// eigene Gespräch direkt auf diesem Server (--local).
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Chat(crate::attach_cmd::hosted::personal::ChatArgs),
    /// Erlaubt oder widerruft das eigene Gespräch direkt auf diesem Server.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    LocalAccess(crate::personal_uia_local_access::Args),
    /// Öffnet eigene Gespräche mit der persönlichen UIA, die auf diesem Gerät bleiben.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Local(crate::attach_cmd::hosted::personal::local::LocalArgs),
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
    /// Zeigt oder ändert das gemeinsame Tagesbudget aller eigenen persönlichen UIAs.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Budget(crate::personal_uia_budget::BudgetArgs),
    /// Zeigt oder ändert, was eine persönliche UIA im Hintergrund darf.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Policy(crate::personal_uia_policy::PolicyArgs),
    /// Verwaltet persönliche Notizen, Erinnerungen und freigegebene Recherchen.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Notebook(crate::personal_uia_workbench::NotebookArgs),
    /// Verwaltet freiwillige Kontaktaufnahme und den persönlichen Posteingang.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Outreach(crate::personal_uia_outreach::UiaOutreachArgs),
    /// Verwaltet explizite, zeitlich begrenzte Freigaben einzelner Erinnerungen.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Memory(crate::personal_uia_memory::MemoryArgs),
    /// Verwaltet Persona, Revisionsverlauf und die ausdrückliche Offenlegung für dieses Gerät.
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
    /// Erlaubt einem Owner-Gerät das Anlegen, Aktualisieren und Stilllegen eigener UIAs oder widerruft es.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Provisioning(crate::personal_uia_provision::access::Args),
    /// Erteilt einem ausgewählten Gerät eine widerrufbare Personal-UIA-Freigabe.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    GrantPersonal {
        #[arg(long)]
        device: String,
        /// Exakte Personal-UIA-Instanz-ID bei mehreren Instanzen.
        #[arg(long)]
        instance: Option<String>,
        /// Ende der Freigabe als RFC-3339-Zeitstempel, höchstens 366 Tage voraus. Nur
        /// für Geräte, die keine Owner-Geräte sind. Ohne Angabe gilt für sie die
        /// Standarddauer ihrer Rolle, für ein Owner-Gerät immer bis zum Widerruf.
        #[arg(
            long,
            required_unless_present_any = ["until_revoked", "instance", "duration"],
            conflicts_with = "until_revoked"
        )]
        expires_at: Option<String>,
        /// Dauer der Freigabe von 1h bis 366d, zum Beispiel 12h, 7d oder 30d. Nur für
        /// Geräte, die keine Owner-Geräte sind. Die Vorschau nennt den genauen
        /// Zeitpunkt und den Befehl zum Bestätigen.
        #[arg(
            long = "for",
            value_name = "DAUER",
            value_parser = parse_grant_duration,
            conflicts_with_all = [
                "expires_at",
                "until_revoked",
                "allow_manage_devices",
                "allow_cancel_tasks",
                "allow_steer_tasks",
                "allow_start_tasks",
                "allow_approval_answers",
                "allow_session_access"
            ]
        )]
        duration: Option<u32>,
        /// Erteilt alle gewählten Rechte bis zum Widerruf. Für ein Owner-Gerät ist das
        /// die Vorgabe. Für ein anderes Gerät ist es eine ausdrückliche Entscheidung,
        /// und die Freigabe ruht, sobald sich seine Rolle ändert.
        #[arg(long, requires = "instance")]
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
        #[arg(long, requires = "instance")]
        manage_lifecycle: bool,
        /// Erlaubt einem Owner-Gerät mit approve, die Geräte dieser UIA aufzulisten und
        /// anderen den Zugriff zu entziehen. Gilt bis zum Widerruf.
        #[arg(
            long,
            requires_all = ["instance", "read_conversation", "send_messages"],
            conflicts_with = "expires_at"
        )]
        allow_manage_devices: bool,
        /// Erlaubt einem Owner-Gerät mit approve, laufende Aufträge dieser UIA zu stoppen.
        /// Gilt bis zum Widerruf.
        #[arg(
            long,
            requires_all = ["instance", "read_conversation", "send_messages", "observe_activity"],
            conflicts_with = "expires_at"
        )]
        allow_cancel_tasks: bool,
        /// Erlaubt einem Owner-Gerät mit approve, laufende Aufträge dieser UIA zu pausieren,
        /// fortzusetzen und anzuweisen. Gilt bis zum Widerruf.
        #[arg(
            long,
            requires_all = ["instance", "read_conversation", "send_messages", "observe_activity"],
            conflicts_with = "expires_at"
        )]
        allow_steer_tasks: bool,
        /// Erlaubt einem Owner-Gerät mit approve, aus einer eigenen Nachricht einen Auftrag
        /// in genau diesem Projektverzeichnis zu starten. Für bis zu vier Verzeichnisse
        /// wiederholbar. Das Gerät sieht nur den Verzeichnisnamen. Gilt bis zum Widerruf.
        #[arg(
            long,
            value_name = "VERZEICHNIS",
            requires_all = ["instance", "read_conversation", "send_messages", "observe_activity"],
            conflicts_with = "expires_at"
        )]
        allow_start_tasks: Vec<std::path::PathBuf>,
        /// Erlaubt einem Owner-Gerät mit approve, offene Rückfragen und Freigaben der
        /// Aufträge dieser UIA zu beantworten. Gilt bis zum Widerruf.
        #[arg(
            long,
            requires_all = ["instance", "read_conversation", "send_messages", "observe_activity"],
            conflicts_with = "expires_at"
        )]
        allow_approval_answers: bool,
        /// Erlaubt einem Owner-Gerät mit approve, gewählte Sitzungen dieses Servers
        /// anzusehen. Mehrere Rechte mit Komma trennen. Gilt bis zum Widerruf.
        #[arg(
            long,
            value_enum,
            value_name = "RECHTE",
            value_delimiter = ',',
            requires_all = ["instance", "read_conversation", "send_messages", "observe_activity"],
            conflicts_with = "expires_at"
        )]
        allow_session_access: Vec<SessionAccessArg>,
        /// Genau diese Sitzung für --allow-session-access. Für bis zu 32 Sitzungen
        /// wiederholbar.
        #[arg(
            long,
            value_name = "SITZUNG",
            requires = "allow_session_access",
            conflicts_with = "allow_all_sessions"
        )]
        allow_session: Vec<String>,
        /// Alle eigenen Sitzungen dieses Servers für --allow-session-access, auch
        /// künftige.
        #[arg(long, requires = "allow_session_access")]
        allow_all_sessions: bool,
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
            | Self::LocalAccess(_)
            | Self::Local(_)
            | Self::Avatar(_)
            | Self::WebLogin { .. }
            | Self::ProvisionPersonal { .. }
            | Self::Provisioning(_)
            | Self::Capabilities { .. }
            | Self::Work { .. }
            | Self::Workbench { .. }
            | Self::Lifecycle(_)
            | Self::Budget(_)
            | Self::Policy(_)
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
        test_support::{TestError, TestResult, ctx},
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
    fn local_conversation_and_remote_host_exclude_each_other() -> TestResult {
        let parse = |rest: &[&'static str]| {
            Cli::try_parse_from(["harw", "uia"].into_iter().chain(rest.iter().copied()))
        };
        for accepted in [
            &["chat"][..],
            &["chat", "--local"],
            &["chat", "--local", "status"],
            &["chat", "--local", "--instance", "uia-example"],
            &["chat", "--host", "studio"],
        ] {
            let cli = parse(accepted).map_err(ctx("conversation"))?;
            assert!(matches!(
                cli.command,
                Some(crate::cli::Command::Uia {
                    action: super::UiaAction::Chat(_),
                })
            ));
        }
        assert!(parse(&["chat", "--local", "--host", "studio"]).is_err());
        assert!(parse(&["chat", "--local", "send"]).is_err());
        Ok(())
    }

    #[test]
    fn local_access_is_enabled_for_one_device_and_instance() -> TestResult {
        let base = ["harw", "uia", "local-access"];
        let enable = ["enable", "--device", "phone", "--instance", "uia-example"];
        for rest in [&["status"][..], &["disable"], &enable] {
            let cli = Cli::try_parse_from(base.into_iter().chain(rest.iter().copied()))
                .map_err(ctx("local access"))?;
            let Some(crate::cli::Command::Uia { action }) = cli.command else {
                return Err(TestError::Missing("uia action"));
            };
            assert!(matches!(action, super::UiaAction::LocalAccess(_)));
            assert!(action.uses_own_configuration_flow());
        }
        for incomplete in [&base[..], &["harw", "uia", "local-access", "enable"]] {
            assert!(Cli::try_parse_from(incomplete.iter().copied()).is_err());
        }
        assert!(
            Cli::try_parse_from(base.into_iter().chain(["enable", "--instance", "x"])).is_err()
        );
        // There is no way to give the permission an end.
        let timed = enable.into_iter().chain(["--for", "24h"]);
        assert!(Cli::try_parse_from(base.into_iter().chain(timed)).is_err());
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
    fn persona_history_is_bounded_and_needs_no_page_arguments() -> TestResult {
        let base = ["harw", "uia", "persona", "--device", "phone", "history"];
        for (extra, expected) in [
            (vec![], "History { before: None, limit: 10 }"),
            (
                vec!["--before", "3", "--limit", "50"],
                "History { before: Some(3), limit: 50 }",
            ),
        ] {
            let cli = Cli::try_parse_from(base.into_iter().chain(extra))
                .map_err(ctx("persona history"))?;
            let Some(crate::cli::Command::Uia {
                action: super::UiaAction::Persona(args),
            }) = cli.command
            else {
                return Err(TestError::Missing("Persona command"));
            };
            // The action stays private to the owning command module.
            assert!(format!("{args:?}").contains(expected));
        }
        for invalid in [["--limit", "0"], ["--limit", "51"], ["--before", "0"]] {
            assert!(Cli::try_parse_from(base.into_iter().chain(invalid)).is_err());
        }
        Ok(())
    }

    #[test]
    fn owner_grant_lasts_until_revoked_unless_an_expiry_is_given() -> TestResult {
        let base = ["harw", "uia", "grant-personal", "--device", "phone"];
        let exact = base.into_iter().chain(["--instance", "studio"]);
        let indefinite = exact.clone().chain(["--until-revoked"]);

        // Only an exact instance can go without an expiry.
        assert!(Cli::try_parse_from(base).is_err());
        assert!(Cli::try_parse_from(base.into_iter().chain(["--until-revoked"])).is_err());
        assert!(
            Cli::try_parse_from(
                indefinite
                    .clone()
                    .chain(["--expires-at", "2027-01-01T10:00:00Z"])
            )
            .is_err()
        );
        let cli = Cli::try_parse_from(exact.clone()).map_err(ctx("default lifetime"))?;
        assert!(matches!(
            cli.command,
            Some(crate::cli::Command::Uia {
                action: super::UiaAction::GrantPersonal {
                    expires_at: None,
                    until_revoked: false,
                    ..
                }
            })
        ));

        let all = [
            "--read-conversation",
            "--send-messages",
            "--observe-activity",
            "--delegate-tasks",
            "--read-persona-revision",
            "--configure",
            "--manage-lifecycle",
            "--allow-manage-devices",
        ];
        let cli = Cli::try_parse_from(indefinite.clone().chain(all))
            .map_err(ctx("every right until revoked"))?;
        assert!(matches!(
            cli.command,
            Some(crate::cli::Command::Uia {
                action: super::UiaAction::GrantPersonal {
                    expires_at: None,
                    until_revoked: true,
                    read_conversation: true,
                    send_messages: true,
                    observe_activity: true,
                    delegate_tasks: true,
                    read_persona_revision: true,
                    configure: true,
                    manage_lifecycle: true,
                    allow_manage_devices: true,
                    ..
                }
            })
        ));
        Cli::try_parse_from(indefinite.clone().chain(["--manage-lifecycle"]))
            .map_err(ctx("lifecycle until revoked"))?;
        for incomplete in [
            &["--send-messages"][..],
            &["--configure", "--read-conversation"],
            &["--delegate-tasks", "--read-conversation", "--send-messages"],
        ] {
            for lifetime in [&["--until-revoked"][..], &[]] {
                let args = exact.clone().chain(lifetime.iter().copied());
                assert!(Cli::try_parse_from(args.chain(incomplete.iter().copied())).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn a_grant_duration_is_bounded_and_replaces_every_other_end() -> TestResult {
        let base = ["harw", "uia", "grant-personal", "--device", "phone"];
        let day = 86_400;
        for (text, seconds) in [
            ("1h", 3600),
            ("12h", 12 * 3600),
            ("7d", 7 * day),
            ("30d", 30 * day),
            ("366d", 366 * day),
        ] {
            // Like an absolute end, a duration needs no exact instance.
            let cli = Cli::try_parse_from(base.into_iter().chain(["--for", text]))
                .map_err(ctx("grant duration"))?;
            assert!(matches!(
                cli.command,
                Some(crate::cli::Command::Uia {
                    action: super::UiaAction::GrantPersonal {
                        expires_at: None,
                        duration: Some(parsed),
                        until_revoked: false,
                        ..
                    }
                }) if parsed == seconds
            ));
        }
        for invalid in [
            "0h",
            "59m",
            "367d",
            "8785h",
            "99999999999d",
            "4294967295d",
            "+5h",
            "-1d",
            "h",
            "",
            "30",
        ] {
            assert!(
                Cli::try_parse_from(base.into_iter().chain(["--for", invalid])).is_err(),
                "{invalid}"
            );
        }
        let exact = base
            .into_iter()
            .chain(["--instance", "studio", "--for", "7d"]);
        Cli::try_parse_from(exact.clone()).map_err(ctx("duration with an instance"))?;
        for conflict in [
            &["--until-revoked"][..],
            &["--expires-at", "2027-01-01T10:00:00Z"],
            &[
                "--allow-manage-devices",
                "--read-conversation",
                "--send-messages",
            ],
        ] {
            assert!(Cli::try_parse_from(exact.clone().chain(conflict.iter().copied())).is_err());
        }
        Ok(())
    }

    #[test]
    fn device_management_needs_chat_rights_and_has_no_expiry() -> TestResult {
        let base = [
            "harw",
            "uia",
            "grant-personal",
            "--device",
            "phone",
            "--allow-manage-devices",
        ];
        let required = [
            &["--instance", "studio"][..],
            &["--read-conversation"],
            &["--send-messages"],
        ];
        let complete = base
            .into_iter()
            .chain(required.into_iter().flatten().copied());
        for lifetime in [&["--until-revoked"][..], &[]] {
            Cli::try_parse_from(complete.clone().chain(lifetime.iter().copied()))
                .map_err(ctx("device management until revoked"))?;
        }
        let expiry = ["--expires-at", "2027-01-01T10:00:00Z"];
        assert!(Cli::try_parse_from(complete.chain(expiry)).is_err());
        for missing in 0..required.len() {
            let args = required
                .into_iter()
                .enumerate()
                .filter(|(index, _)| *index != missing)
                .flat_map(|(_, flag)| flag.iter().copied());
            assert!(Cli::try_parse_from(base.into_iter().chain(args)).is_err());
        }
        Ok(())
    }

    #[test]
    fn rights_over_work_need_the_sight_of_it_and_have_no_expiry() -> TestResult {
        let base = ["harw", "uia", "grant-personal", "--device", "phone"];
        let required = [
            "--instance=studio",
            "--read-conversation",
            "--send-messages",
            "--observe-activity",
        ];
        let rights = [
            "--allow-cancel-tasks",
            "--allow-steer-tasks",
            "--allow-start-tasks=/srv/notes",
            "--allow-start-tasks=/srv/offers",
            "--allow-approval-answers",
            "--allow-session-access=observe,history",
        ];
        let complete = base.into_iter().chain(required).chain(rights);
        let cli = Cli::try_parse_from(complete.clone()).map_err(ctx("rights over work"))?;
        assert!(matches!(
            cli.command,
            Some(crate::cli::Command::Uia {
                action: super::UiaAction::GrantPersonal {
                    delegate_tasks: false,
                    allow_cancel_tasks: true,
                    allow_steer_tasks: true,
                    allow_start_tasks,
                    allow_approval_answers: true,
                    allow_session_access,
                    allow_all_sessions: false,
                    ..
                }
            }) if allow_start_tasks.len() == 2
                && allow_session_access
                    == [super::SessionAccessArg::Observe, super::SessionAccessArg::History]
        ));
        // None of the other rights brings the answer right or the sight of
        // sessions along.
        let others = rights.into_iter().filter(|right| {
            *right != "--allow-approval-answers" && !right.starts_with("--allow-session-access")
        });
        let cli = Cli::try_parse_from(base.into_iter().chain(required).chain(others))
            .map_err(ctx("other rights over work"))?;
        assert!(matches!(
            cli.command,
            Some(crate::cli::Command::Uia {
                action: super::UiaAction::GrantPersonal {
                    allow_steer_tasks: true,
                    allow_approval_answers: false,
                    allow_session_access,
                    ..
                }
            }) if allow_session_access.is_empty()
        ));
        // A selection needs a right, and only one selection is possible.
        let basis = base.into_iter().chain(required);
        for (args, valid) in [
            (&["--allow-session=s1"][..], false),
            (&["--allow-all-sessions"][..], false),
            (
                &["--allow-session-access=follow", "--allow-all-sessions"][..],
                true,
            ),
            (
                &[
                    "--allow-session-access=follow,approval-notices",
                    "--allow-session=s1",
                    "--allow-session=s2",
                ][..],
                true,
            ),
            (
                &[
                    "--allow-session-access=follow",
                    "--allow-session=s1",
                    "--allow-all-sessions",
                ][..],
                false,
            ),
            (
                &["--allow-session-access=steer", "--allow-session=s1"][..],
                true,
            ),
            (
                &["--allow-session-access=stop", "--allow-session=s1"][..],
                false,
            ),
        ] {
            let args = basis.clone().chain(args.iter().copied());
            assert_eq!(Cli::try_parse_from(args).is_ok(), valid);
        }
        for right in rights {
            for end in ["--for=7d", "--expires-at=2027-01-01T10:00:00Z"] {
                let args = base.into_iter().chain(required).chain([right, end]);
                assert!(Cli::try_parse_from(args).is_err(), "{right} {end}");
            }
            for missing in required {
                let args = base
                    .into_iter()
                    .chain(required.into_iter().filter(|flag| *flag != missing))
                    .chain([right, "--until-revoked"]);
                assert!(Cli::try_parse_from(args).is_err(), "{right} {missing}");
            }
        }
        Ok(())
    }

    #[test]
    fn the_shared_budget_takes_limits_quotas_and_a_status_request() -> TestResult {
        let base = ["harw", "uia", "budget", "--device", "phone"];
        let set = base.into_iter().chain([
            "set",
            "--tokens",
            "1000",
            "--concurrency",
            "2",
            "--quota",
            "studio:tokens=500",
        ]);
        let cli = Cli::try_parse_from(set.clone()).map_err(ctx("set the budget"))?;
        assert!(matches!(
            cli.command,
            Some(crate::cli::Command::Uia {
                action: super::UiaAction::Budget(_),
            })
        ));
        for invalid in [
            ["--quota", "studio"],
            ["--quota", "studio:tokens=1,tokens=2"],
            ["--cost-usd", "0.0000001"],
        ] {
            assert!(Cli::try_parse_from(set.clone().chain(invalid)).is_err());
        }
        let cli = Cli::try_parse_from(base.into_iter().chain(["status", "--json"]))
            .map_err(ctx("budget status"))?;
        assert!(cli.global.json);
        assert!(matches!(
            cli.command,
            Some(crate::cli::Command::Uia { action }) if action.uses_own_configuration_flow()
        ));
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
