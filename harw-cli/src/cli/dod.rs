//! Grammar of `harw dod` (PL-97 D3): the Harw-DoD suite from the command
//! line — read-only status, findings, sensor health, doctor and config
//! check, plus the root-only service control that mirrors
//! `make -C harw-dod enable|disable|restart|enable-warden`.
//!
//! The help texts are German like the rest of the `harw` grammar.

#[cfg(all(target_os = "linux", feature = "onion"))]
use std::num::NonZeroU64;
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

// Genau eine Auswahl ergibt einen Beleg. Kein Doc-Kommentar, siehe oben.
#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, PartialEq, Eq, Args)]
#[group(required = true, multiple = false)]
pub struct DodEvidenceSelector {
    /// Exportierter Befunddatensatz.
    #[arg(long)]
    pub finding_record: bool,
    /// Schutzbelege zu diesem Befund.
    #[arg(long)]
    pub defense_audit: bool,
    /// Protokollauszug genau dieser systemd-Unit. Benötigt --since und --until.
    #[arg(long, value_name = "UNIT", requires_all = ["since", "until"], value_hint = ValueHint::Other)]
    pub unit: Option<String>,
    /// Nur Metadaten und Prüfsumme dieser Datei, nie ihr Inhalt.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub file: Option<PathBuf>,
}

#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum DodEvidenceAction {
    /// Übersicht aller gesicherten Belege mit Verlauf, Lücken und Speicherbedarf, ohne Inhalt.
    /// Entfernt abgelaufene Belege.
    List,
    /// Sichert genau einen Beleg verschlüsselt auf diesem Gerät. Ohne --confirm nur Vorschau.
    Collect {
        #[command(flatten)]
        occurrence: DodOccurrence,
        #[command(flatten)]
        selector: DodEvidenceSelector,
        /// Beginn des Protokollauszugs nach RFC 3339. Nur mit --unit.
        #[arg(long, requires = "unit")]
        since: Option<String>,
        /// Ende des Protokollauszugs nach RFC 3339, höchstens 24 Stunden nach dem Beginn.
        /// Nur mit --unit.
        #[arg(long, requires = "unit")]
        until: Option<String>,
        /// Aufbewahrung in Tagen (1 bis 365). Danach bleibt nur ein Löschnachweis.
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u16).range(1..=365))]
        retain_days: u16,
        #[command(flatten)]
        review: DodReview,
    },
    /// Wertet gesicherte Belege dieses Befunds in einem isolierten Job aus. Führt sie nie aus.
    /// Erfordert die Freigaben custody und analyze. Pro Freigabe ist nur eine Analyse möglich.
    Examine {
        #[command(flatten)]
        occurrence: DodOccurrence,
        /// ID eines gesicherten Belegs. Bis zu viermal möglich.
        #[arg(long = "id", value_name = "ID", required = true)]
        ids: Vec<String>,
        #[command(flatten)]
        review: DodReview,
    },
    /// Schreibt einen Beleg unverschlüsselt in eine neue Datei. Ohne --confirm nur Vorschau.
    Export {
        /// ID des gesicherten Belegs.
        #[arg(long)]
        id: String,
        /// Vollständiger Pfad der neuen Datei in einem eigenen Verzeichnis.
        #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
        to: PathBuf,
        #[command(flatten)]
        review: DodReview,
    },
    /// Löscht einen Beleg vorzeitig. Ein Löschnachweis ohne Inhalt bleibt erhalten.
    Delete {
        /// ID des gesicherten Belegs.
        #[arg(long)]
        id: String,
        #[command(flatten)]
        review: DodReview,
    },
}

// Womit die Wiederherstellung auf einen bekannten Stand kommt. Kein
// Doc-Kommentar, siehe oben.
#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct DodRecoveryReferences {
    /// Vertrauenswürdiges Paket mit Name, exakter Version und Digest (sha256:… oder sha512:…).
    /// Mehrfach möglich.
    #[arg(long, num_args = 3, value_names = ["NAME", "VERSION", "DIGEST"])]
    pub package: Vec<String>,
    /// Vertrauenswürdiges Image mit Name, exakter Version und Digest. Mehrfach möglich.
    #[arg(long, num_args = 3, value_names = ["NAME", "VERSION", "DIGEST"])]
    pub image: Vec<String>,
    /// Geprüfte Konfiguration mit Name oder Pfad, Version und Digest. Mehrfach möglich.
    #[arg(long, num_args = 3, value_names = ["NAME", "VERSION", "DIGEST"])]
    pub configuration: Vec<String>,
    /// Sicherung mit Name, Umfang der Wiederherstellung, Zeitpunkt nach RFC 3339 und Digest.
    /// Mehrfach möglich.
    #[arg(long, num_args = 4, value_names = ["NAME", "UMFANG", "ZEITPUNKT", "DIGEST"])]
    pub backup: Vec<String>,
    /// Nur der Name eines Zugangs, der erneuert werden soll, nie sein Wert. Mehrfach möglich.
    #[arg(long, value_name = "NAME")]
    pub credential: Vec<String>,
    /// Vollständiger Pfad des frisch gestarteten Dienstes unter /sys/fs/cgroup. Den Teil danach
    /// nennt `systemctl show -p ControlGroup`.
    #[arg(long, value_name = "CGROUP")]
    pub target: Option<String>,
    /// Dieser Teil ist für den Vorfall nicht nötig. Mehrfach möglich.
    #[arg(long, value_enum)]
    pub not_needed: Vec<DodRecoveryOmission>,
}

#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DodRecoveryOmission {
    /// Konfiguration unverändert übernehmen.
    Configuration,
    /// Keine Daten wiederherstellen.
    Data,
    /// Keine Zugänge erneuern.
    Credentials,
}

/// Ausgang eines Schritts nach Angabe des Eigentümers.
#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DodRecoveryOutcome {
    /// Begonnen, Ausgang noch offen.
    Running,
    /// Abgeschlossen.
    Done,
    /// Fehlgeschlagen. Ein neuer Versuch benötigt eine neue Genehmigung.
    Failed,
    /// Ausgang unklar. Zuerst klären, nicht wiederholen.
    Uncertain,
}

/// Wer den Schritt außerhalb von Harw ausgeführt hat.
#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DodRecoveryExecutor {
    /// Der Eigentümer selbst.
    Owner,
    /// Der zuständige Operator.
    Operator,
    /// Eine gesondert bestätigte Einrichtung.
    Setup,
}

#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum DodRecoveryAction {
    /// Legt den Wiederherstellungsplan eines Vorfalls an oder ersetzt ihn durch eine neue
    /// Fassung. Fehlende Angaben bleiben als Hindernis sichtbar. Ohne --confirm nur Vorschau.
    Plan {
        /// Exakte Vorfall-ID.
        #[arg(long)]
        incident: String,
        #[command(flatten)]
        references: DodRecoveryReferences,
        #[command(flatten)]
        review: DodReview,
    },
    /// Genehmigt genau einen Schritt. Harw führt ihn nicht aus. Ohne --confirm nur Vorschau.
    ApproveStep {
        /// Exakte Vorfall-ID.
        #[arg(long)]
        incident: String,
        /// Exakte ID des Schritts aus dem Plan.
        #[arg(long)]
        step: String,
        #[command(flatten)]
        review: DodReview,
    },
    /// Hält den Ausgang eines genehmigten Schritts fest. Ohne --confirm nur Vorschau.
    RecordStep {
        /// Exakte Vorfall-ID.
        #[arg(long)]
        incident: String,
        /// Exakte ID des Schritts aus dem Plan.
        #[arg(long)]
        step: String,
        /// Tatsächlicher Ausgang. Ein unklarer Ausgang wird nie automatisch wiederholt.
        #[arg(long, value_enum)]
        outcome: DodRecoveryOutcome,
        /// Wer den Schritt ausgeführt hat.
        #[arg(long, value_enum)]
        executor: DodRecoveryExecutor,
        /// ID eines gesicherten Belegs dieses Vorfalls.
        #[arg(long, value_name = "ID")]
        evidence: Option<String>,
        #[command(flatten)]
        review: DodReview,
    },
    /// Prüft das neu gestartete Ziel unabhängig von den gemeldeten Schritten. Nur eine bestandene
    /// und bestätigte Prüfung gilt als wiederhergestellt.
    Verify {
        /// Exakte Vorfall-ID.
        #[arg(long)]
        incident: String,
        #[command(flatten)]
        review: DodReview,
    },
}

/// Teil eines Vorfalls, den eine zweite Assistenz sehen darf.
#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DodReviewField {
    /// Regel, Schwere und Zeit der Beobachtungen.
    Findings,
    /// Höchste Schwere und Zahl der betroffenen Ziele.
    Impact,
    /// Beobachteter Zustand der Sperren.
    Containment,
    /// Arten der vorhandenen Belege, ohne deren Inhalt.
    Evidence,
    /// Schutzaktionen und ihr Ausgang.
    Receipts,
}

#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum DodReviewerAction {
    /// Lässt eine zweite Assistenz genau einen Vorfall prüfen. Sie sieht nur die in der Vorschau
    /// gezeigten Belege und erhält keine weitere Aufgabe. Ihr Widerspruch ändert nichts.
    /// Ohne --confirm nur Vorschau.
    Authorize {
        /// Exakte Vorfall-ID.
        #[arg(long)]
        incident: String,
        /// Exakte ID der zweiten Assistenz im selben Profil.
        #[arg(long)]
        reviewer: String,
        /// Freigegebener Teil des Vorfalls, mehrfach möglich. Ohne Angabe alle fünf.
        #[arg(long = "field", value_enum)]
        fields: Vec<DodReviewField>,
        /// Zusätzlich die erste Einschätzung mitgeben. Ohne diese Option erfährt die zweite
        /// Assistenz nur, dass sie zurückgehalten wird.
        #[arg(long)]
        include_conclusion: bool,
        /// Höchstzahl der Tokens für die Prüfung.
        #[arg(
            long,
            default_value = "16000",
            value_parser = clap::value_parser!(u32).range(2048..=100_000)
        )]
        max_tokens: u32,
        /// Höchstdauer der Prüfung in Sekunden.
        #[arg(
            long,
            default_value = "300",
            value_parser = clap::value_parser!(u32).range(10..=3600)
        )]
        wall_secs: u32,
        /// Optionales Ende nach RFC 3339, höchstens bis zum Ende des Leserechts.
        #[arg(long)]
        expires_at: Option<String>,
        #[command(flatten)]
        review: DodReview,
    },
    /// Zeigt Zweitprüfungen und offene Freigaben eines Vorfalls. Startet und wiederholt nichts.
    Show {
        /// Exakte Vorfall-ID.
        #[arg(long)]
        incident: String,
    },
    /// Nimmt eine offene Freigabe zurück und beendet ihre Prüfung. Gespeicherte Ergebnisse
    /// bleiben erhalten. Ohne --confirm nur Vorschau.
    Revoke {
        /// Exakte Vorfall-ID.
        #[arg(long)]
        incident: String,
        /// Exakte ID der zweiten Assistenz.
        #[arg(long)]
        reviewer: String,
        #[command(flatten)]
        review: DodReview,
    },
}

#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum DodCheckAction {
    /// Erlaubt der Assistenz, bei einem neuen Befund dieser Zuweisung die gewählten Quellen
    /// einmal selbst zu lesen. Erfordert die Freigabe diagnose und die Prüferlaubnis aus
    /// `harw uia notebook diagnose requester`. Ersetzt eine frühere Erlaubnis. Ohne --confirm
    /// nur Vorschau.
    Allow {
        /// Revision der Prüferlaubnis aus `harw uia notebook diagnose requester show`. Eine neue
        /// Prüferlaubnis benötigt auch hier eine neue Bestätigung.
        #[arg(long)]
        permission: NonZeroU64,
        /// Position der Quelle in dieser Prüferlaubnis, beginnend mit 1. Bis zu viermal möglich.
        #[arg(long = "source", required = true, value_name = "NUMMER", value_parser = clap::value_parser!(u8).range(1..=4))]
        sources: Vec<u8>,
        /// Zustand der dort freigegebenen Sitzung lesen.
        #[arg(long)]
        inspect_session: bool,
        /// Alter des letzten Ereignisses lesen.
        #[arg(long)]
        status: bool,
        /// Eine begrenzte Seite mit Fortschrittsmarkern lesen.
        #[arg(long)]
        progress: bool,
        /// Höchstzahl einzelner Abfragen je Prüfung.
        #[arg(long, default_value = "12", value_parser = clap::value_parser!(u32).range(1..=12))]
        max_queries: u32,
        /// Höchstdauer einer Prüfung in Sekunden.
        #[arg(long, default_value = "45", value_parser = clap::value_parser!(u16).range(20..=90))]
        max_secs: u16,
        /// Höchstzahl der Prüfungen innerhalb von 24 Stunden. Jede zählt zusätzlich als Lauf der
        /// Zuweisung.
        #[arg(long, default_value = "4", value_parser = clap::value_parser!(u16).range(1..=24))]
        budget: u16,
        /// Eine Aufzeichnung verwenden, die mit `requester approve-capture` gesondert freigegeben
        /// wurde. Ohne beides wird nie aufgezeichnet.
        #[arg(long)]
        capture: bool,
        /// Keinen Vorschlag hinterlegen, wenn eine Prüfung über diese Erlaubnis hinausginge.
        #[arg(long)]
        no_escalate: bool,
        /// Optionales Ende nach RFC 3339, höchstens bis zum Ende des Leserechts. Ohne Angabe
        /// gilt die Erlaubnis bis zum Widerruf.
        #[arg(long)]
        expires_at: Option<String>,
        #[command(flatten)]
        review: DodReview,
    },
    /// Zeigt Erlaubnis, Prüfungen, Verknüpfungen und Vorschläge. Startet und wiederholt nichts.
    Show,
    /// Nimmt die Erlaubnis zurück. Es beginnt keine weitere Prüfung, das Ergebnis einer laufenden
    /// wird verworfen. Gespeicherte Ergebnisse bleiben erhalten. Ohne --confirm nur Vorschau.
    Withdraw(DodReview),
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
    /// Verwaltet lokale Vorlieben und Lernvorschläge je Feld unter einer gesonderten Lernfreigabe.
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
    /// Zeigt den Wiederherstellungsplan des Vorfalls mit Hindernissen und möglichen nächsten
    /// Schritten. Ändert nichts am Plan.
    Recover(DodOccurrence),
    /// Führt den Wiederherstellungsplan eines Vorfalls Schritt für Schritt. Jede Änderung
    /// benötigt eine eigene Bestätigung, Harw führt keinen Schritt aus.
    Recovery {
        /// Auszuführende Plan-Aktion.
        #[command(subcommand)]
        action: DodRecoveryAction,
    },
    /// Holt zu einem Vorfall die Meinung einer zweiten eigenen Assistenz ein. Sie sieht nur
    /// freigegebene Belege, die erste Einschätzung nur mit --include-conclusion. Ein Widerspruch
    /// wird angezeigt und ändert nichts.
    Review {
        /// Auszuführende Aktion der Zweitprüfung.
        #[command(subcommand)]
        action: DodReviewerAction,
    },
    /// Verwaltet lesende Prüfungen, welche die Assistenz bei einem neuen Befund selbst beginnen
    /// darf. Ohne diese Erlaubnis beginnt keine.
    Checks {
        /// Auszuführende Aktion der Prüferlaubnis.
        #[command(subcommand)]
        action: DodCheckAction,
    },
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
    /// Sichert Belege zu einem Befund, wertet sie isoliert aus oder gibt sie als Datei heraus.
    Evidence {
        /// Auszuführende Beleg-Aktion.
        #[command(subcommand)]
        action: DodEvidenceAction,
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

    #[cfg(all(target_os = "linux", feature = "onion"))]
    fn collect(arguments: &[&str]) -> Result<DodEvidenceAction, clap::Error> {
        #[derive(clap::Parser)]
        struct Wrapper {
            #[command(flatten)]
            assistant: DodAssistantArgs,
        }
        let scope = "assistant --owner-device d --instance a --rule exec evidence collect \
                     --finding-id F --sentinel S --sequence 7 --record-digest R";
        let parsed = <Wrapper as clap::Parser>::try_parse_from(
            scope.split_whitespace().chain(arguments.iter().copied()),
        )?;
        match parsed.assistant.action {
            DodAssistantAction::Evidence { action } => Ok(action),
            _ => Err(clap::Error::new(clap::error::ErrorKind::InvalidSubcommand)),
        }
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    fn recovery(arguments: &[&str]) -> Result<DodRecoveryAction, clap::Error> {
        #[derive(clap::Parser)]
        struct Wrapper {
            #[command(flatten)]
            assistant: DodAssistantArgs,
        }
        let scope = "assistant --owner-device d --instance a --rule exec recovery";
        let parsed = <Wrapper as clap::Parser>::try_parse_from(
            scope.split_whitespace().chain(arguments.iter().copied()),
        )?;
        match parsed.assistant.action {
            DodAssistantAction::Recovery { action } => Ok(action),
            _ => Err(clap::Error::new(clap::error::ErrorKind::InvalidSubcommand)),
        }
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn a_recovery_reference_is_complete_or_refused() -> Result<(), clap::Error> {
        let plan = ["plan", "--incident", "X"];
        let with = |arguments: &[&str]| recovery(&[&plan[..], arguments].concat());
        let first = ["--package", "app", "1.2", "sha256:a"];
        let second = ["--package", "lib", "3", "sha256:b"];
        let action = with(&[&first[..], &second, &["--not-needed", "data"]].concat())?;
        let DodRecoveryAction::Plan { references, .. } = action else {
            return Err(clap::Error::new(clap::error::ErrorKind::InvalidSubcommand));
        };
        assert_eq!(
            references.package,
            ["app", "1.2", "sha256:a", "lib", "3", "sha256:b"]
        );
        assert_eq!(references.not_needed, [DodRecoveryOmission::Data]);
        let backup = "--backup nightly /srv 2026-10-10T10:00:00Z sha256:c";
        let backup: Vec<_> = backup.split(' ').collect();
        assert!(with(&backup).is_ok());
        for refused in [&first[..3], &backup[..4], &["--not-needed", "package"]] {
            assert!(with(refused).is_err(), "{refused:?}");
        }
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn a_recorded_step_names_its_outcome_and_executor() {
        let step = ["record-step", "--incident", "X", "--step", "Y"];
        let outcome = ["--outcome", "uncertain"];
        let executor = ["--executor", "operator"];
        let with = |arguments: &[&str]| recovery(&[&step[..], arguments].concat());
        assert!(with(&[outcome, executor].concat()).is_ok());
        for refused in [&outcome[..], &executor, &["--outcome", "verified"]] {
            assert!(with(refused).is_err(), "{refused:?}");
        }
        assert!(recovery(&["verify", "--incident", "X"]).is_ok());
        assert!(recovery(&["verify"]).is_err());
        assert!(recovery(&["execute", "--incident", "X"]).is_err());
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    fn reviewer(arguments: &[&str]) -> Result<DodReviewerAction, clap::Error> {
        #[derive(clap::Parser)]
        struct Wrapper {
            #[command(flatten)]
            assistant: DodAssistantArgs,
        }
        let scope = "assistant --owner-device d --instance a --rule exec review";
        let parsed = <Wrapper as clap::Parser>::try_parse_from(
            scope.split_whitespace().chain(arguments.iter().copied()),
        )?;
        match parsed.assistant.action {
            DodAssistantAction::Review { action } => Ok(action),
            _ => Err(clap::Error::new(clap::error::ErrorKind::InvalidSubcommand)),
        }
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn a_second_opinion_needs_an_exact_incident_and_reviewer() -> Result<(), clap::Error> {
        let named = ["authorize", "--incident", "X", "--reviewer", "b"];
        let with = |arguments: &[&str]| reviewer(&[&named[..], arguments].concat());
        let DodReviewerAction::Authorize {
            fields,
            include_conclusion,
            max_tokens,
            wall_secs,
            expires_at,
            ..
        } = with(&["--field", "impact", "--field", "receipts"])?
        else {
            return Err(clap::Error::new(clap::error::ErrorKind::InvalidSubcommand));
        };
        assert_eq!(fields, [DodReviewField::Impact, DodReviewField::Receipts]);
        // The first opinion has its own switch and is off.
        assert!(!include_conclusion);
        assert_eq!((max_tokens, wall_secs, expires_at), (16_000, 300, None));
        assert!(with(&["--include-conclusion"]).is_ok());
        for refused in [
            ["--field", "conclusion"],
            ["--max-tokens", "2047"],
            ["--max-tokens", "100001"],
            ["--wall-secs", "9"],
            ["--wall-secs", "3601"],
        ] {
            assert!(with(&refused).is_err(), "{refused:?}");
        }
        for refused in [&named[..3], &["authorize", "--reviewer", "b"]] {
            assert!(reviewer(refused).is_err(), "{refused:?}");
        }
        assert!(reviewer(&["revoke", "--incident", "X", "--reviewer", "b"]).is_ok());
        assert!(reviewer(&["revoke", "--incident", "X"]).is_err());
        assert!(reviewer(&["show", "--incident", "X"]).is_ok());
        assert!(reviewer(&["show", "--incident", "X", "--confirm", "T"]).is_err());
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    fn checks(arguments: &[&str]) -> Result<DodCheckAction, clap::Error> {
        #[derive(clap::Parser)]
        struct Wrapper {
            #[command(flatten)]
            assistant: DodAssistantArgs,
        }
        let scope = "assistant --owner-device d --instance a --rule exec checks";
        let parsed = <Wrapper as clap::Parser>::try_parse_from(
            scope.split_whitespace().chain(arguments.iter().copied()),
        )?;
        match parsed.assistant.action {
            DodAssistantAction::Checks { action } => Ok(action),
            _ => Err(clap::Error::new(clap::error::ErrorKind::InvalidSubcommand)),
        }
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn a_check_names_its_permission_and_sources_within_limits() -> Result<(), clap::Error> {
        let named = ["allow", "--permission", "3", "--source", "1"];
        let with = |arguments: &[&str]| checks(&[&named[..], arguments].concat());
        let DodCheckAction::Allow {
            permission,
            sources,
            inspect_session,
            status,
            progress,
            max_queries,
            max_secs,
            budget,
            capture,
            no_escalate,
            expires_at,
            review,
        } = with(&["--source", "4", "--status"])?
        else {
            return Err(clap::Error::new(clap::error::ErrorKind::InvalidSubcommand));
        };
        assert_eq!((permission.get(), sources), (3, vec![1, 4]));
        assert!(status && !inspect_session && !progress);
        assert_eq!((max_queries, max_secs, budget), (12, 45, 4));
        // A recording is never part of the plain permission.
        assert!(!capture && !no_escalate);
        assert_eq!((expires_at, review.confirm), (None, None));
        for refused in [
            ["--source", "0"],
            ["--source", "5"],
            ["--max-queries", "0"],
            ["--max-queries", "13"],
            ["--max-secs", "19"],
            ["--max-secs", "91"],
            ["--budget", "0"],
            ["--budget", "25"],
        ] {
            assert!(with(&refused).is_err(), "{refused:?}");
        }
        for refused in [
            &named[..3],
            &["allow", "--source", "1"],
            &["allow", "--permission", "0", "--source", "1"],
        ] {
            assert!(checks(refused).is_err(), "{refused:?}");
        }
        assert!(checks(&["withdraw"]).is_ok());
        assert!(checks(&["withdraw", "--confirm", "T"]).is_ok());
        assert!(checks(&["show"]).is_ok());
        assert!(checks(&["show", "--confirm", "T"]).is_err());
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    fn preferences(arguments: &[&str]) -> Result<DodPreferenceAction, clap::Error> {
        #[derive(clap::Parser)]
        struct Wrapper {
            #[command(flatten)]
            assistant: DodAssistantArgs,
        }
        let scope = "assistant --owner-device d --instance a --rule exec preferences";
        let parsed = <Wrapper as clap::Parser>::try_parse_from(
            scope.split_whitespace().chain(arguments.iter().copied()),
        )?;
        match parsed.assistant.action {
            DodAssistantAction::Preferences { action } => Ok(action),
            _ => Err(clap::Error::new(clap::error::ErrorKind::InvalidSubcommand)),
        }
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn a_lesson_needs_an_exact_incident_and_candidate() -> Result<(), clap::Error> {
        let named = ["--incident", "X", "--candidate", "Y"];
        for command in ["accept", "reject"] {
            assert!(preferences(&[&[command][..], &named[..]].concat()).is_ok());
            assert!(preferences(&[&[command][..], &named[..2]].concat()).is_err());
            assert!(preferences(&[&[command][..], &named[2..]].concat()).is_err());
        }
        assert!(preferences(&["reword", "--lesson", "Y"]).is_ok());
        assert!(preferences(&["remove", "--lesson", "Y"]).is_ok());
        assert!(preferences(&["remove"]).is_err());

        let note = ["annotate", "--receipt", "R", "--rationale", "X"];
        assert!(preferences(&note).is_ok());
        assert!(preferences(&note[..3]).is_ok());
        assert!(preferences(&["annotate", "--receipt", "R", "--clear-rationale"]).is_ok());
        assert!(preferences(&[&note[..], &["--clear-rationale"]].concat()).is_err());

        assert_eq!(
            preferences(&["review"])?,
            DodPreferenceAction::Review { incident: None }
        );
        assert!(preferences(&["review", "--incident", "X"]).is_ok());
        assert!(preferences(&["review", "--confirm", "T"]).is_err());
        for (name, field) in [
            ("limitation", DodPreferenceField::Limitation),
            ("incident-lesson", DodPreferenceField::IncidentLesson),
            ("policy-improvement", DodPreferenceField::PolicyImprovement),
        ] {
            let action = preferences(&["enable", "--field", name])?;
            assert!(
                matches!(action, DodPreferenceAction::Enable { control, .. } if control.field == field)
            );
        }
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn evidence_needs_exactly_one_selector() -> Result<(), clap::Error> {
        let window = [
            "--since",
            "2026-10-10T10:00:00Z",
            "--until",
            "2026-10-10T11:00:00Z",
        ];
        let unit = ["--unit", "ssh.service"];
        let mut accepted = vec![
            vec!["--finding-record"],
            vec!["--defense-audit"],
            vec!["--file", "/etc/hostname"],
        ];
        accepted.push(unit.into_iter().chain(window).collect());
        for arguments in &accepted {
            let action = collect(arguments)?;
            let DodEvidenceAction::Collect {
                selector,
                retain_days,
                ..
            } = action
            else {
                return Err(clap::Error::new(clap::error::ErrorKind::InvalidSubcommand));
            };
            assert_eq!(retain_days, 30);
            assert_eq!(
                (
                    selector.finding_record,
                    selector.defense_audit,
                    selector.unit.is_some(),
                    selector.file.is_some(),
                ),
                (
                    arguments[0] == "--finding-record",
                    arguments[0] == "--defense-audit",
                    arguments[0] == "--unit",
                    arguments[0] == "--file",
                )
            );
        }
        for refused in [
            &["--finding-record", "--defense-audit"][..],
            &[],
            &["--finding-record", "--file", "/etc/hostname"],
            &unit,
            &["--unit", "ssh.service", "--since", window[1]],
            &["--unit", "ssh.service", "--until", window[3]],
            &["--finding-record", "--since", window[1]],
            &["--finding-record", "--retain-days", "0"],
            &["--finding-record", "--retain-days", "366"],
        ] {
            assert!(collect(refused).is_err(), "{refused:?}");
        }
        assert!(collect(&["--finding-record", "--retain-days", "365"]).is_ok());
        Ok(())
    }
}
