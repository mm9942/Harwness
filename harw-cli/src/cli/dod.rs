//! Grammar of `harw dod` (PL-97 D3): the Harw-DoD suite from the command
//! line — read-only status, findings, sensor health, doctor and config
//! check, plus the root-only service control that mirrors
//! `make -C harw-dod enable|disable|restart|enable-warden`.
//!
//! The help texts are German like the rest of the `harw` grammar.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum, ValueHint};

#[cfg(all(target_os = "linux", feature = "onion"))]
mod preferences;
#[cfg(all(target_os = "linux", feature = "onion"))]
pub use preferences::*;

/// Aktionen des `harw dod`-Subcommands.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum DodAction {
    /// Zeigt den Zustand der Suite: Installation, Konfiguration, Units,
    /// Warden, Sensoren und Befunde (funktioniert auch ohne installierte Suite).
    Status,
    /// Prüft lesend die Voraussetzungen (cgroup v2, BTF, Landlock,
    /// systemd, Daemons, Units, Konfiguration, Exporte); ändert nichts.
    Doctor,
    /// Listet die jüngsten Befunde aus dem Export, neueste zuerst.
    Findings(DodFindingsArgs),
    /// Zeigt die verifizierten modellverfassten Verdicts des Host-Dispatchers.
    Verdicts {
        /// Höchstzahl der angezeigten Verdicts (1 bis 64), neueste zuerst.
        #[arg(short = 'n', long, default_value_t = 16, value_parser = clap::value_parser!(u32).range(1..=64))]
        limit: u32,
        /// Modellverfasste Begründung ausgeben.
        #[arg(long)]
        rationale: bool,
    },
    /// Liest offene Operator-Fragen und gespeicherte Antworten vom laufenden Gateway.
    Inbox(DodInboxArgs),
    /// Sendet genau eine gespeicherte Frage-Antwort-Anfrage; keine automatische Wiederholung.
    Answer(DodAnswerArgs),
    /// Bindet eine vorhandene persönliche UIA an eine Regel des lokalen, verifizierten DoD.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Assistant(DodAssistantArgs),
    /// Zeigt die lokale, gerätegebundene Kennung zur einmaligen Konfiguration einer DoD-Übersicht.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    OverviewBinding {
        /// Bereits registriertes Owner-Gerät auf diesem Server.
        #[arg(long)]
        device: String,
    },
    /// Liest nur aktuelle Hinweise der zugewiesenen Assistenten auf den gewählten Onion-Hosts.
    #[cfg(feature = "onion-dod-client")]
    Assigned {
        /// Eingerichteter Onion-Alias. Für bis zu acht verschiedene Hosts einzeln wiederholen.
        #[arg(long = "host", required = true, value_name = "ALIAS", value_parser = assignment_host)]
        hosts: Vec<String>,
    },
    /// Zeigt den Gesundheitsbericht des Sentinels (`health.json`).
    Sensors,
    /// Prüft die Systemkonfiguration oder gibt eine Profilvorlage aus.
    Config {
        /// Auszuführende Konfigurations-Aktion.
        #[command(subcommand)]
        action: DodConfigAction,
    },
    /// Prüft die Konfiguration und aktiviert die Beobachtung
    /// (`harw-dod.target`). Die Warden-Aktivierung bleibt unverändert. Nur als root.
    Enable,
    /// Beendet die Beobachtung und die unabhängigen Dienste nach dem Entzug
    /// der Freigaben. Offene Sperren verhindern das Abschalten.
    /// Nur als root.
    Disable,
    /// Prüft die Konfiguration und startet die Beobachtung neu. Nur als root.
    Restart,
    /// Zeigt oder schaltet den Warden (Durchsetzung); Schalten nur als root.
    Warden {
        /// Auszuführende Warden-Aktion.
        #[command(subcommand)]
        action: DodWardenAction,
    },
    /// Zeigt, setzt oder entfernt das DoD-Triage-Modell im Home
    /// (`[dod.triage] model`); ohne Aktion `show`. Nur für Menschen, kein
    /// Modell-Werkzeug (PL-100 WP1.9).
    Model {
        /// Auszuführende Modell-Aktion; ohne Angabe `show`.
        #[command(subcommand)]
        action: Option<DodModelAction>,
    },
    /// Gibt die eingebetteten systemd-Units aus `deploy/` aus; installiert,
    /// aktiviert und startet nichts.
    Install {
        /// Eingebettete systemd-Unit ausgeben (z. B. `harw-warden.socket`); ohne UNIT alle.
        #[arg(long, value_name = "UNIT", num_args = 0..=1, value_hint = ValueHint::Other)]
        print_systemd: Option<Option<String>>,
    },
}

#[cfg(feature = "onion-dod-client")]
fn assignment_host(alias: &str) -> Result<String, String> {
    harw_session_remote::alias::validate_alias(alias)
        .map_err(|_| "Gib einen einzelnen gültigen Host-Alias an.".to_owned())?;
    Ok(alias.to_owned())
}

#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct DodAssistantArgs {
    /// Aktives Owner-Gerät des angemeldeten Benutzers.
    #[arg(long)]
    pub owner_device: String,
    /// Vorhandene Instanz-ID ohne automatische Auswahl.
    #[arg(long)]
    pub instance: String,
    /// Genau eine Regel des installierten Sentinels. Nur für share nicht erforderlich.
    #[arg(long, default_value = "", hide_default_value = true)]
    pub rule: String,
    #[command(subcommand)]
    pub action: DodAssistantAction,
}

#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct DodOccurrence {
    /// UUID des konkreten Befunds aus dem Export.
    #[arg(long)]
    pub finding_id: String,
    /// UUID der Sentinel-Instanz aus dem Export.
    #[arg(long)]
    pub sentinel: String,
    /// Positive Sequenznummer des Befunds in dieser Sentinel-Instanz.
    #[arg(long)]
    pub sequence: u64,
    /// Unveränderter Digest des exportierten Befunddatensatzes.
    #[arg(long)]
    pub record_digest: String,
}

#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct DodReview {
    /// Bestätigungswert aus der unveränderten Vorschau. Ohne Wert nur Vorschau.
    #[arg(long)]
    pub confirm: Option<String>,
}

// Weitere Regeln und Grenzen einer Zuweisung. Ohne jede Angabe gilt nur die
// eine Regel. Kein Doc-Kommentar, clap würde ihn als Hilfe von assign zeigen.
#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct DodAssignmentTerms {
    /// Weitere Regel neben --rule. Mehrfach möglich.
    #[arg(long, value_name = "REGEL")]
    pub also_rule: Vec<String>,
    /// Regelklasse: egress, endpoint, structure, baseline oder sensor-health. Mehrfach möglich.
    #[arg(long, value_name = "KLASSE")]
    pub class: Vec<String>,
    /// Nur Befunde dieses Sensors. Mehrfach möglich. Ohne Angabe alle Sensoren.
    #[arg(long, value_name = "SENSOR")]
    pub source: Vec<String>,
    /// Mindestabstand selbst begonnener Läufe in Sekunden (Standard 3600).
    #[arg(long)]
    pub cadence_secs: Option<u32>,
    /// Höchstzahl der Läufe der gesamten Zuweisung (Standard 24). Sie erneuert sich nicht mit der Zeit.
    #[arg(long)]
    pub max_runs: Option<u16>,
    /// Höchstzahl der Modell-Token der gesamten Zuweisung, ohne Erneuerung mit der Zeit.
    /// Mit 0 ist kein Modellaufruf erlaubt (Standard).
    #[arg(long)]
    pub max_tokens: Option<u32>,
    /// Modell für Sicherheitsbewertungen, unabhängig vom Chatmodell. Ohne Angabe bleibt alles
    /// lokal und ohne Modell. Benötigt --max-tokens über 0. Die Vorschau zeigt Ziel und
    /// gesendete Felder.
    #[arg(long, value_name = "PROVIDER/MODELL")]
    pub processor: Option<String>,
    /// Höchstzahl gleichzeitiger Läufe (Standard 1).
    #[arg(long)]
    pub concurrency: Option<u8>,
    /// IANA-Zeitzone der Ruhezeit, z. B. Europe/Berlin.
    #[arg(long, requires_all = ["quiet_from", "quiet_until"])]
    pub quiet_zone: Option<String>,
    /// Beginn der Ruhezeit für freiwillige Hinweise als HH:MM.
    #[arg(long, value_name = "HH:MM", value_parser = parse_minute, requires_all = ["quiet_zone", "quiet_until"])]
    pub quiet_from: Option<u16>,
    /// Ende der Ruhezeit als HH:MM. Sie darf über Mitternacht reichen.
    #[arg(long, value_name = "HH:MM", value_parser = parse_minute, requires_all = ["quiet_zone", "quiet_from"])]
    pub quiet_until: Option<u16>,
    /// Mindestabstand freiwilliger Hinweise in Sekunden (Standard 3600).
    #[arg(long)]
    pub min_interval_secs: Option<u32>,
    /// Mindestschwere freiwilliger Hinweise (Standard medium). Pflichtwarnungen bleiben unberührt.
    #[arg(long, value_enum)]
    pub severity_floor: Option<DodSeverity>,
    /// Kürzere Aufbewahrung gelernter Hinweise in Sekunden. Eine Lernfreigabe benötigt dann
    /// ein Ende innerhalb dieser Zeit.
    #[arg(long)]
    pub retain_secs: Option<u32>,
}

#[cfg(all(target_os = "linux", feature = "onion"))]
impl DodAssignmentTerms {
    /// Any given value asks for an assignment with stored limits.
    #[must_use]
    pub fn requested(&self) -> bool {
        *self != Self::default()
    }
}

/// Local minute of the day from exactly `HH:MM`.
#[cfg(all(target_os = "linux", feature = "onion"))]
fn parse_minute(value: &str) -> Result<u16, String> {
    let two = |text: &str| {
        (text.len() == 2 && text.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| text.parse::<u16>().ok())
            .flatten()
    };
    value
        .split_once(':')
        .and_then(|(hour, minute)| Some((two(hour)?, two(minute)?)))
        .filter(|(hour, minute)| *hour < 24 && *minute < 60)
        .map(|(hour, minute)| hour * 60 + minute)
        .ok_or_else(|| format!("`{value}`: erwartet HH:MM von 00:00 bis 23:59"))
}

/// Zugriff des angegebenen Geräts auf die Zuweisungen dieser Assistenz.
#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DodSharingAccess {
    /// Zuweisungen und wirksame Freigaben ansehen.
    Read,
    /// Zusätzlich Änderungen prüfen und nach eigener Bestätigung speichern.
    Manage,
    /// Zugriff dieses Geräts beenden.
    Off,
}

#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DodDecisionUse {
    Normal,
    Pin,
    Ignore,
    Forget,
}

#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum DodAssistantAction {
    /// Zeigt Zuweisung, eigene Rechte, letzte Analyse und lokale Entscheidungshinweise.
    Show,
    /// Neue primäre Zuweisung ohne Rechte. Ersetzt vorherige Zuweisung und deren Freigaben.
    Assign {
        /// Optionales Ende nach RFC 3339. Ohne Angabe gilt die Zuweisung bis zum Widerruf.
        #[arg(long)]
        expires_at: Option<String>,
        #[command(flatten)]
        terms: DodAssignmentTerms,
        #[command(flatten)]
        review: DodReview,
    },
    /// Leserecht für genau diese Zuweisung mit optionalen zusätzlichen Aufgaben.
    Grant {
        /// Optionales Ende nach RFC 3339, höchstens bis zum Ende der Zuweisung.
        /// Ohne Angabe gilt das Recht genauso lange wie die Zuweisung.
        #[arg(long)]
        expires_at: Option<String>,
        /// Triage- und Schutzverlauf zum Befund einordnen.
        #[arg(long)]
        orient: bool,
        /// Vorschläge zur manuellen Prüfung vorbereiten.
        #[arg(long)]
        recommend: bool,
        /// Normalisierte Metadaten in einem isolierten Auftrag analysieren.
        #[arg(long)]
        analyze: bool,
        /// Offene Schritte zur Wiederherstellung ermitteln.
        #[arg(long)]
        recover: bool,
        /// Bestätigte menschliche Entscheidungen als lokale Hinweise aufnehmen.
        #[arg(long)]
        learn: bool,
        /// Freiwillige Hinweise innerhalb der Kontaktregeln. Erfordert eine Zuweisung mit Grenzen.
        #[arg(long)]
        notify: bool,
        /// Verwandte Beobachtungen verknüpfen. Erfordert eine Zuweisung mit Grenzen.
        #[arg(long)]
        correlate: bool,
        /// Vorab erlaubte lesende Prüfungen. Erfordert eine Zuweisung mit Grenzen.
        #[arg(long)]
        diagnose: bool,
        /// Zugewiesene Befunde im persönlichen Chat erläutern. Erfordert eine Zuweisung mit Grenzen.
        #[arg(long)]
        chat_evidence: bool,
        /// Freigegebene Belege sichern. Erfordert eine Zuweisung mit Grenzen.
        #[arg(long)]
        custody: bool,
        #[command(flatten)]
        review: DodReview,
    },
    /// Gibt dem angegebenen Owner-Gerät Einsicht in die Zuweisungen oder beendet sie.
    /// Gewährt der Assistenz keine Aufgabe.
    Share {
        /// Ansehen, verwalten oder beenden.
        #[arg(long, value_enum)]
        access: DodSharingAccess,
        #[command(flatten)]
        review: DodReview,
    },
    /// Entzieht alle Leserechte und löscht optionale Entscheidungshinweise.
    Revoke(DodReview),
    /// Beendet die Zuweisung. DoD, Warnungen und laufende Schutzmaßnahmen bleiben bestehen.
    Unassign(DodReview),
    /// Löscht gelernte Entscheidungshinweise unabhängig vom originalen Audit.
    Forget(DodReview),
    /// Korrigiert nur die Verwendung eines Hinweises. Der Originalentscheid bleibt unverändert.
    Decision {
        /// Request-UUID des bereits bestätigten Entscheids.
        #[arg(long)]
        receipt: String,
        /// Künftige Verwendung des lokalen Hinweises.
        #[arg(long, value_enum)]
        usage: DodDecisionUse,
        #[command(flatten)]
        review: DodReview,
    },
    /// Verwaltet lokale Vorlieben je Feld unter einer gesonderten Lernfreigabe.
    Preferences {
        #[command(subcommand)]
        action: DodPreferenceAction,
    },
    /// Zeigt einen bestätigten Vorfall ohne Rohtext des Sensors.
    Observe(DodOccurrence),
    /// Verknüpft den Befund mit dem verfügbaren Triage- und Schutzverlauf. Mit einem gewählten
    /// Modell für Sicherheitsbewertungen geht eine begrenzte Zusammenfassung an das angezeigte Ziel.
    Orient(DodOccurrence),
    /// Bereitet einen befristeten Vorschlag zur unabhängigen manuellen Prüfung vor.
    Recommend(DodOccurrence),
    /// Ermittelt offene Wiederherstellungsschritte ohne Freigabe und Neustart.
    Recover(DodOccurrence),
    /// Zeigt einen gespeicherten Vorfall mit seinen Vorschlägen. Ändert nichts.
    Incident {
        /// Exakte Vorfall-ID aus einer früheren Ausgabe.
        #[arg(long)]
        id: String,
    },
    /// Analysiert nur normalisierte Metadaten in einem separaten, obligatorisch isolierten Job.
    Analyze {
        #[command(flatten)]
        occurrence: DodOccurrence,
        #[command(flatten)]
        review: DodReview,
    },
    /// Übernimmt genau einen bestätigten menschlichen Entscheid als lokalen Hinweis.
    Learn {
        #[command(flatten)]
        occurrence: DodOccurrence,
        /// Exakte Request-UUID eines vorhandenen Antwortbelegs.
        #[arg(long)]
        receipt: String,
        #[command(flatten)]
        review: DodReview,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct DodInboxArgs {
    /// Geschützter lokaler Gateway-Socket; sonst der bestehende Profil-Standard.
    #[arg(long, value_hint = ValueHint::FilePath)]
    pub socket: Option<PathBuf>,
    /// Nächste Fragenseite: OWNER_EPOCH:REVISION aus der vorherigen Ausgabe.
    #[arg(long, value_name = "EPOCH:REVISION")]
    pub after: Option<String>,
    /// Exakt gespeicherte Antwort für diese Request-UUID abfragen.
    #[arg(long, value_name = "REQUEST_UUID")]
    pub receipt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct DodAnswerArgs {
    /// JSON mit request_id, unverändertem ticket und answer:
    /// allow_current, treat_as_low oder treat_normally (nur Triage-Routing).
    /// Diese Datei für die Auflösung eines unklaren Ergebnisses behalten.
    #[arg(value_hint = ValueHint::FilePath)]
    pub request: PathBuf,
    /// Pfad zum lokalen Gateway-Socket. Ohne Angabe gilt der Standard des Profils.
    #[arg(long, value_hint = ValueHint::FilePath)]
    pub socket: Option<PathBuf>,
}

/// Filter von `harw dod findings`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct DodFindingsArgs {
    /// Höchstzahl der Befunde (1 bis 200).
    #[arg(
        short = 'n',
        long = "limit",
        value_name = "N",
        default_value_t = 50,
        value_parser = clap::value_parser!(u32).range(1..=200)
    )]
    pub limit: u32,
    /// Mindestschwere der Befunde.
    #[arg(long, value_enum, value_name = "SCHWERE")]
    pub severity: Option<DodSeverity>,
    /// Nur Befunde dieser Regel (z. B. `structure-drift`).
    #[arg(long, value_name = "REGEL", value_hint = ValueHint::Other)]
    pub rule: Option<String>,
    /// Nur Befunde der letzten Zeitspanne, z. B. `90m`, `24h` oder `7d`.
    #[arg(long, value_name = "DAUER", value_parser = parse_since)]
    pub since: Option<Duration>,
    /// Nur Befunde aus der eigenen cgroup dieses Jobs (Job-ID wie in `/jobs`;
    /// ohne eigene Job-cgroup keine).
    #[arg(long = "job", value_name = "JOB-ID", value_hint = ValueHint::Other)]
    pub job: Option<String>,
}

/// Mindestschwere für `harw dod findings --severity`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DodSeverity {
    /// Alle Befunde.
    Info,
    /// Ab `low`.
    Low,
    /// Ab `medium`.
    Medium,
    /// Ab `high`.
    High,
    /// Nur `critical`.
    Critical,
}

/// Aktionen von `harw dod config`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum DodConfigAction {
    /// Prüft die Harw-DoD-Systemkonfiguration (Standard `/etc/harw-dod/config.toml`).
    Check {
        /// Statt der Systemkonfiguration genau diese Datei prüfen.
        #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
        config: Option<PathBuf>,
    },
    /// Gibt das DoD-Profil für harws Job-cgroups unter der delegierten
    /// cgroup-Wurzel aus, dazu den passenden `[dod] allowed_cgroup_prefixes`-
    /// Eintrag für harws Konfiguration.
    Suggest {
        /// Stattdessen systemd-Drop-ins ausgeben: `--cgroup-root <Wurzel>` für
        /// harw-sentinel und die Startreihenfolge für harw-probe-bpf.
        #[arg(long)]
        drop_in: bool,
    },
}

/// Aktionen von `harw dod model` (PL-100 WP1.9).
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum DodModelAction {
    /// Zeigt das wirksame Triage-Modell samt Provider, Lokalität und Modus.
    Show,
    /// Setzt `[dod.triage] model` im Home auf `<provider>/<modell>`.
    Set {
        /// Modellreferenz `<provider>/<modell>`, z. B. `local/qwen2.5`.
        #[arg(value_name = "PROVIDER/MODELL", value_hint = ValueHint::Other)]
        model: String,
    },
    /// Entfernt `[dod.triage] model` aus dem Home (danach wirkt `notify`).
    Clear,
}

/// Aktionen von `harw dod warden`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub enum DodWardenAction {
    /// Zeigt, ob der Warden aktiviert ist (Socket und Freigabedatei).
    Status,
    /// Legt `/etc/harw-dod/warden.enable` an und aktiviert den Warden-Socket.
    /// Nur als root.
    Enable,
    /// Stoppt Warden-Socket und -Dienst nach Entzug der Escalator-Freigabe
    /// und entfernt die Freigabedatei. Verweigert bei offenen Sperren.
    /// Nur als root.
    Disable,
}

/// Longest accepted `--since` span (one year).
const MAX_SINCE: Duration = Duration::from_secs(366 * 24 * 3600);

/// Parses `--since`: a positive number followed by `s`, `m`, `h` or `d`.
fn parse_since(value: &str) -> Result<Duration, String> {
    let value = value.trim();
    let split = value
        .find(|c: char| !c.is_ascii_digit())
        .ok_or_else(|| format!("`{value}`: Einheit fehlt (s, m, h oder d)"))?;
    let (number, unit) = value.split_at(split);
    let number: u64 = number
        .parse()
        .map_err(|_| format!("`{value}`: erwartet z. B. `90m`, `24h` oder `7d`"))?;
    let factor = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return Err(format!("`{value}`: Einheit muss s, m, h oder d sein")),
    };
    let span = Duration::from_secs(number.saturating_mul(factor));
    if span.is_zero() || span > MAX_SINCE {
        return Err(format!("`{value}`: erlaubt sind 1s bis 366d"));
    }
    Ok(span)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dod_since_accepts_the_four_units_and_rejects_the_rest() {
        assert_eq!(parse_since("90m"), Ok(Duration::from_secs(5400)));
        assert_eq!(parse_since("24h"), Ok(Duration::from_secs(86_400)));
        assert_eq!(parse_since("7d"), Ok(Duration::from_secs(7 * 86_400)));
        assert_eq!(parse_since("30s"), Ok(Duration::from_secs(30)));
        for bad in ["", "24", "h", "0h", "1y", "-1h", "400d", "1.5h"] {
            assert!(parse_since(bad).is_err(), "{bad}");
        }
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn quiet_minutes_need_an_exact_local_time() {
        for (text, minute) in [("00:00", 0), ("07:05", 425), ("23:59", 1439)] {
            assert_eq!(parse_minute(text), Ok(minute));
        }
        for bad in ["", "7:05", "24:00", "12:60", "12", "+1:00", "12:00:00"] {
            assert!(parse_minute(bad).is_err(), "{bad}");
        }
        assert!(!DodAssignmentTerms::default().requested());
        assert!(
            DodAssignmentTerms {
                max_runs: Some(24),
                ..DodAssignmentTerms::default()
            }
            .requested()
        );
        assert!(
            DodAssignmentTerms {
                processor: Some("local/small".into()),
                ..DodAssignmentTerms::default()
            }
            .requested()
        );
    }
}
