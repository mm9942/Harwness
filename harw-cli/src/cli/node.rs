//! Grammatik von `harw device` und `harw node` (PL-94, Zyklus N1): enrollte
//! Geräte des Own-Cloud-Listeners verwalten und den Listener-Zustand zeigen.

use clap::{Subcommand, ValueEnum, ValueHint};

/// Liest die Dauer eines Gerätezugangs wie `12h` oder `30d` als Sekunden.
#[cfg(all(target_os = "linux", feature = "onion"))]
fn parse_access_duration(value: &str) -> Result<u32, String> {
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

/// Berechtigungsstufe eines enrollten Geräts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DeviceTier {
    /// Nur lesen und beobachten.
    #[value(name = "observer")]
    Observer,
    /// Sitzungen bedienen.
    #[value(name = "operator")]
    Operator,
    /// Sitzungen und Einstellungen pflegen.
    #[value(name = "maintainer")]
    Maintainer,
    /// Volle Rechte; braucht beim Erhöhen `--yes-owner`.
    #[value(name = "owner")]
    Owner,
}

/// Aktionen des `harw device`-Subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum DeviceAction {
    /// Listet die enrollten Geräte (Gerät, Node-ID, Mandant, Tier, Status, Label)
    /// mit dem Ende ihrer Rolle und ihrer Assistentenzugänge.
    ///
    /// Zeilen der Registry-Datei, die der Parser verwirft, werden mit
    /// Zeilennummer als Warnung gemeldet; sie gewähren weiterhin nichts.
    List,
    /// Setzt den Tier eines Geräts; ändert nur dessen Zeile in `node-devices.conf`.
    ///
    /// Die Datei wird atomar (temporäre Datei + Umbenennen, Modus 0600)
    /// geschrieben, Kommentare und andere Zeilen bleiben unverändert. Der Tier
    /// wirkt beim nächsten Handshake des Geräts.
    SetTier {
        /// Geräte-ID (genau eine Zeile der Registry muss passen).
        #[arg(value_name = "DEVICE", value_hint = ValueHint::Other)]
        device: String,
        /// Neuer Tier.
        #[arg(value_enum, value_name = "TIER")]
        tier: DeviceTier,
        /// Bestätigt ausdrücklich das Erhöhen auf `owner`.
        #[arg(long)]
        yes_owner: bool,
    },
    /// Widerruft ein Gerät (idempotent).
    ///
    /// Neue Handshakes werden sofort abgelehnt; ein laufendes Gateway kappt
    /// bestehende Verbindungen beim nächsten Registry-Scan.
    Revoke {
        /// Geräte-ID.
        #[arg(value_name = "DEVICE", value_hint = ValueHint::Other)]
        device: String,
    },
    /// Zeigt die Anfragen auf Gerätezugang mit ihrem Stand.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Requests,
    /// Beantwortet Anfragen auf Gerätezugang.
    ///
    /// Ohne ID öffnet sich die Liste im Terminal, mit eigener Bestätigung vor
    /// jeder Entscheidung. Mit ID und Dauer zeigt der Befehl nur die Vorschau;
    /// erst `--confirm` mit dem dort genannten Wert genehmigt.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Approve {
        /// Kennung der Anfrage aus `harw device requests`.
        #[arg(value_name = "ID", value_hint = ValueHint::Other)]
        id: Option<String>,
        /// Dauer des Zugangs von 1h bis 366d, zum Beispiel 12h oder 30d.
        #[arg(
            long = "for",
            value_name = "DUR",
            value_parser = parse_access_duration,
            requires = "id",
            conflicts_with = "until_revoked"
        )]
        duration: Option<u32>,
        /// Der Zugang gilt bis zum Widerruf. Für Owner-Geräte die einzige Wahl.
        #[arg(long, requires = "id")]
        until_revoked: bool,
        /// Führt genau die Vorschau mit diesem Wert aus.
        #[arg(long, value_name = "DIGEST", requires = "id")]
        confirm: Option<String>,
    },
    /// Lehnt eine Anfrage auf Gerätezugang ab. Der bisherige Zugang bleibt.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Refuse {
        /// Kennung der Anfrage aus `harw device requests`.
        #[arg(value_name = "ID", value_hint = ValueHint::Other)]
        id: String,
    },
    /// Fügt ein neues Gerät mit dem Code hinzu, den es anzeigt.
    ///
    /// Der Code (`HARW:ENROLL:1:…`) wird eingefügt oder über die
    /// Standardeingabe übergeben. Danach fragt der Befehl im Terminal nach
    /// Rolle, Dauer und Assistentenzugang. Nur hier entsteht ein Owner-Gerät.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Add {
        /// Datei mit dem Code oder dem JSON-Export der App.
        #[arg(long, value_name = "FILE", value_hint = ValueHint::FilePath)]
        file: Option<std::path::PathBuf>,
    },
    /// Verbindet diesen Rechner als Client mit einem vorhandenen Server.
    ///
    /// Zeigt den Code dieses Rechners (`HARW:ENROLL:1:…`) für `harw device add`
    /// auf dem Server und fragt danach nach dem Code des Servers. Der Schlüssel
    /// liegt im AuthHub dieses Profils. Ein erneuter Aufruf setzt fort.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Join {
        /// Name, unter dem der Server hier gespeichert wird.
        #[arg(long, value_name = "ALIAS")]
        name: Option<String>,
        /// Name dieses Rechners in der Geräteliste des Servers.
        #[arg(long, value_name = "NAME")]
        label: Option<String>,
        /// Datei mit dem Code oder dem JSON-Profil des Servers.
        #[arg(long, value_name = "FILE", value_hint = ValueHint::FilePath)]
        file: Option<std::path::PathBuf>,
    },
}

/// Aktionen des `harw node`-Subcommands.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum NodeAction {
    /// Prüft und exportiert eine ausdrücklich genehmigte Empfängerbindung.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    RolloverRecipient(crate::onion_rollover::recipients::Arguments),
    /// Zeigt `[session_listener]`, Bind-Adresse, Dateirechte, Gerätezahlen und Probleme.
    ///
    /// Liest und erzeugt keinen Schlüssel im Auth-Hub.
    Status,
    /// Zeigt den beobachteten Zustand der Onion-Dienste, Kanäle und versiegelten Nachrichten.
    ///
    /// Liest nur den Schnappschuss des laufenden Gateways. Was nicht beobachtet
    /// wurde, heißt unbekannt; veröffentlicht bedeutet nicht erreichbar.
    Connections {
        /// Absolute, private Worker-Freigabe: zeigt auch die Warteschlange des Absenders.
        #[arg(long, value_name = "FILE", value_hint = ValueHint::FilePath)]
        sender_config: Option<std::path::PathBuf>,
        /// Absolute, private Empfängerfreigabe: zeigt auch den Empfangsbestand.
        ///
        /// Die Abfrage sperrt den Bestand kurz; eine gleichzeitige Zustellung kann abgewiesen werden.
        #[arg(long, value_name = "FILE", value_hint = ValueHint::FilePath)]
        recipient_config: Option<std::path::PathBuf>,
    },
}

/// Aktionen des `harw admin`-Subcommands (Admin-Konto und Enrollment-Webdienst).
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum AdminAction {
    /// Legt das Admin-Konto an (Benutzername, E-Mail, Passwort zweimal, optional TOTP).
    Init,
    /// Setzt das Passwort neu und löscht Fehlversuchszähler und Sperre.
    Passwd,
    /// Richtet TOTP ein (zeigt otpauth-URI und QR) oder schaltet es mit `--disable` ab.
    Totp {
        /// TOTP abschalten und das versiegelte Geheimnis vergessen.
        #[arg(long)]
        disable: bool,
    },
    /// Zeigt Konto, TOTP, Sperrstatus, Adressen und Dateirechte (nie Geheimnisse).
    Status,
    /// Startet den Webdienst (nur Loopback, Adresse aus `[admin] listen`).
    Serve,
    /// Lokale Benutzer-Geräte-Bindungen im aktiven Gateway-Profil; erteilt keine Gateway-Rechte.
    Membership {
        #[command(subcommand)]
        action: AdminMembershipAction,
    },
    /// Verwaltet verschlüsselte Zustelljournale ohne Nachrichtenversand.
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    ChildInfoJournal {
        #[command(flatten)]
        options: crate::admin::child_info_journal::Arguments,
    },
    /// Stellt getrennte Endpunktschlüssel und signierte Nachweise offline aus.
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    EndpointCredentials {
        #[command(flatten)]
        options: crate::admin::endpoint_credentials::Arguments,
    },
    /// Verwaltet die getrennte Onion-Identität für interne Laufzeit-Peers.
    OnionInternalIdentity {
        #[arg(long)]
        config: std::path::PathBuf,
        #[arg(value_enum)]
        operation: InternalOnionIdentityOperation,
    },
    /// Übernimmt signierte interne Adresswechsel mit unabhängigem Prüfstand.
    #[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
    OnionInternalRecipient {
        #[arg(long)]
        config: std::path::PathBuf,
        #[command(subcommand)]
        operation: InternalRecipientOperation,
    },
    /// Erstellt oder prüft getrennte Signaturschlüssel für Client- und interne Onion-Adressen.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    OnionLocatorAuthorities {
        #[command(flatten)]
        options: crate::onion_rollover::authority::Arguments,
    },
    /// Verwaltet den lokalen Wechsel genau eines überwachten Onion-Dienstes.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    OnionRollover {
        #[command(flatten)]
        options: crate::onion_rollover::operator::Arguments,
    },
    /// Sichert oder prüft die signierte aktive Onion-Generation bei gestopptem Dienst.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    OnionManagedIdentity {
        #[command(flatten)]
        options: crate::onion_rollover::backup::Arguments,
    },
    /// Verwaltet die verschlüsselte Sicherung der festen Client-Onion-Identität.
    OnionClientIdentity {
        /// Nur die separate ältere R18-Dienstidentität verwenden.
        #[arg(long)]
        agent_tools: bool,
        #[arg(value_enum)]
        operation: ClientOnionIdentityOperation,
    },
    /// Rotiert die Onion-Identität bewusst: neue .onion-Adresse beim nächsten Gateway-Start.
    /// Alle Geräte müssen danach einmal direkt neu verbunden werden. Ohne `--yes` passiert nichts.
    OnionRotate {
        /// Rotation tatsächlich ausführen.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum InternalOnionIdentityOperation {
    Provision,
    Backup,
    Restore,
    /// Vorhandene Klartextsicherung gegen die laufende Identität prüfen und versiegeln.
    Migrate,
}

#[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum InternalRecipientOperation {
    /// Erstellt ein neues Journal und den getrennten Prüfstand für Generation eins.
    Provision,
    /// Prüft den lokal gespeicherten Stand ohne Verbindung zum Dienst.
    Status,
    /// Klärt einen unterbrochenen Schreibvorgang anhand des ursprünglichen Journals.
    Reconcile,
    /// Prüft ein signiertes Angebot oder eine Entscheidung aus der Austauschdatei.
    Ingest { file: std::path::PathBuf },
    /// Prüft die unabhängig zugestellte signierte Historie vor dem nächsten Verbindungsaufbau.
    Recover { file: std::path::PathBuf },
    /// Prüft die Veröffentlichung und gleicht die exakte Quittung ab.
    Sync,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ClientOnionIdentityOperation {
    /// Neue Client-Identität und versiegelte Sicherung ohne Veröffentlichung anlegen.
    Provision,
    Backup,
    Restore,
    /// Vorhandene Klartextsicherung gegen die lokale Identität prüfen und versiegeln.
    Migrate,
}

/// Explizite Mitgliedschaftsverwaltung durch den lokalen Eigentümer des Gateway-Zustands.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum AdminMembershipAction {
    /// Liest exakte Geräte-, Node-, Mandanten-ID und vollständigen Fingerabdruck.
    Inspect {
        #[arg(long)]
        device: String,
    },
    /// Bindet ein bestehendes enrolltes Gerät; ohne --user wird eine neue Benutzer-ID ausgegeben.
    Issue {
        #[arg(long)]
        device: String,
        #[arg(long)]
        node: String,
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        key_fingerprint: String,
        /// Vorhandene, lokal ausgestellte Benutzer-ID im selben Mandanten.
        #[arg(long)]
        user: Option<String>,
    },
    /// Widerruft exakt diese Mitgliedschaft, nicht die Geräteanmeldung.
    Revoke {
        #[arg(long)]
        device: String,
        #[arg(long)]
        node: String,
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        key_fingerprint: String,
        #[arg(long)]
        user: String,
    },
}
