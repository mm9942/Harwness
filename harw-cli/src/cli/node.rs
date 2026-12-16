//! Grammatik von `harw device` und `harw node` (PL-94, Zyklus N1): enrollte
//! Geräte des Own-Cloud-Listeners verwalten und den Listener-Zustand zeigen.

use clap::{Subcommand, ValueEnum, ValueHint};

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
    /// Listet die enrollten Geräte (Gerät, Node-ID, Mandant, Tier, Status, Label).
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
}

/// Aktionen des `harw node`-Subcommands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub enum NodeAction {
    /// Zeigt `[session_listener]`, Bind-Adresse, Dateirechte, Gerätezahlen und Probleme.
    ///
    /// Liest und erzeugt keinen Schlüssel im Auth-Hub.
    Status,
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
    /// Verwaltet die getrennte Onion-Identität für interne Laufzeit-Peers.
    OnionInternalIdentity {
        #[arg(long)]
        config: std::path::PathBuf,
        #[arg(value_enum)]
        operation: InternalOnionIdentityOperation,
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
