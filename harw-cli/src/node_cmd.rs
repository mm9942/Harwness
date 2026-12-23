//! `harw node status`: `[session_listener]`, Bind-Adresse, Dateirechte,
//! Gerätezahlen und Probleme des Own-Cloud-Listeners (PL-94, Zyklus N1).
//! `harw node connections`: beobachteter Zustand der Onion-Dienste, Kanäle und
//! versiegelten Nachrichten des laufenden Listeners.
//!
//! # Beschreibung
//! `connections` liest einen Schnappschuss vom Statussocket des Gateways und
//! nennt weder Adressen noch Node-IDs, Pfade oder Inhalte. Was niemand
//! beobachtet hat oder nicht lesbar ist, heißt unbekannt; eine veröffentlichte
//! Dienstbeschreibung gilt nie als erreichbar.
//!
//! Für `status` gilt:
//! Rein lesend. Der Auth-Hub wird weder gelesen noch angesprochen und es wird
//! kein Schlüssel erzeugt (Schlüssel-Bootstrap und -Prüfung gehören zu
//! `harw node init`/`doctor`, Zyklus N2). Das Zustandsverzeichnis ist
//! `<profil>/session-host/remote/` wie bei `harw gateway`.

use std::path::{Path, PathBuf};

use harw_config::SessionListenerSection;
use harw_node_listener::DeviceRegistry;
use serde_json::{Value, json};

#[cfg(all(target_os = "linux", feature = "onion-internal-probe"))]
use crate::admin::child_info_journal::{recipient_queue, sender_queue};
use crate::cli::{GlobalArgs, NodeAction};
use crate::device_cmd::clean;
use crate::output::Printer;
use crate::session_listener::{
    Check, CheckState, ConnectionSnapshot, FamilyStatus, PEERS_FILE, RefusalCounts, ServiceStatus,
    parse_peers, parse_tier, plan, resolve_listen,
};

/// Dateiname der Geräte-Registry (siehe `harw-node-listener`).
const REGISTRY_FILE: &str = harw_node_listener::identity::REGISTRY_FILE;

/// Führt `harw node …` aus.
///
/// # Errors
/// Ein deutscher Fehlertext, wenn das Home nicht auflösbar oder die Ausgabe
/// nicht schreibbar ist. Eine nicht ladbare Konfiguration ist *kein* Fehler,
/// sondern ein gemeldetes Problem.
pub(crate) fn run(g: &GlobalArgs, action: NodeAction) -> Result<(), String> {
    match action {
        #[cfg(all(target_os = "linux", feature = "onion"))]
        NodeAction::RolloverRecipient(args) => crate::onion_rollover::recipients::run(g, args),
        NodeAction::Status => {
            let home = crate::home::resolve_home(g.home.clone())?;
            let dir = crate::session_serve_remote::remote_state_dir(&home)?;
            let loaded = harw_home::config_layers(&home)
                .map_err(|error| error.to_string())
                .and_then(|layers| {
                    harw_config::discover_config(&layers).map_err(|error| error.to_string())
                })
                .map(|config| config.harness.session_listener);
            let report = match loaded {
                Ok(section) => status(Some(&section), None, &dir),
                Err(error) => status(None, Some(error), &dir),
            };
            Printer::new(g.output()).value(&report.text(), report.json())
        }
        NodeAction::Connections {
            sender_config,
            recipient_config,
        } => connections(g, sender_config.as_deref(), recipient_config.as_deref()),
    }
}

/// Ein fehlender Listener ist ein Befund, kein Fehler. Die Journale von
/// Absender und Empfänger werden nur auf ausdrückliche Angabe gelesen.
fn connections(
    g: &GlobalArgs,
    sender_config: Option<&Path>,
    recipient_config: Option<&Path>,
) -> Result<(), String> {
    let home = crate::home::resolve_home(g.home.clone())?;
    let dir = crate::session_serve_remote::remote_state_dir(&home)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Laufzeit für die Statusabfrage nicht verfügbar".to_owned())?;
    let report = ConnectionReport {
        snapshot: runtime.block_on(fetch(&dir)),
        sender: sender_config.map(sender_queue),
        recipient: recipient_config.map(recipient_queue),
    };
    Printer::new(g.output()).value(&report.text(), report.json())
}

/// Dieser Build enthält keine versiegelten Journale.
#[cfg(not(all(target_os = "linux", feature = "onion-internal-probe")))]
fn sender_queue(_path: &Path) -> Option<Value> {
    None
}

/// Dieser Build enthält keine versiegelten Journale.
#[cfg(not(all(target_os = "linux", feature = "onion-internal-probe")))]
fn recipient_queue(_path: &Path) -> Option<Value> {
    None
}

/// Liest den Schnappschuss des laufenden Listeners. Jeder Fehler bedeutet
/// unbekannt, nie einen gesunden oder leeren Zustand.
#[cfg(unix)]
async fn fetch(remote_dir: &Path) -> Option<ConnectionSnapshot> {
    use crate::session_listener::{MAX_STATUS_BYTES, STATUS_DIR, STATUS_SOCKET};
    use tokio::io::AsyncReadExt as _;

    let path = remote_dir.join(STATUS_DIR).join(STATUS_SOCKET);
    let read = async {
        let stream = tokio::net::UnixStream::connect(path).await.ok()?;
        // Erst die Gegenstelle prüfen, dann lesen.
        if stream.peer_cred().ok()?.uid() != rustix::process::geteuid().as_raw() {
            return None;
        }
        let mut bytes = Vec::new();
        stream
            .take(MAX_STATUS_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
            .ok()?;
        if bytes.len() as u64 > MAX_STATUS_BYTES {
            return None;
        }
        serde_json::from_slice::<ConnectionSnapshot>(&bytes).ok()
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), read)
        .await
        .ok()?
}

#[cfg(not(unix))]
async fn fetch(_remote_dir: &Path) -> Option<ConnectionSnapshot> {
    None
}

/// Befund von `harw node connections`.
struct ConnectionReport {
    /// `None` ohne laufenden, lesbaren Listener.
    snapshot: Option<ConnectionSnapshot>,
    /// Außen `None`: nicht abgefragt. Innen `None`: nicht lesbar.
    sender: Option<Option<Value>>,
    recipient: Option<Option<Value>>,
}

const UNKNOWN: &str = "unbekannt";

fn number(value: Option<u64>) -> String {
    value.map_or_else(|| UNKNOWN.to_owned(), |value| value.to_string())
}

/// UTC-Zeitpunkt aus Unix-Millisekunden.
fn utc(ms: Option<u64>) -> Option<String> {
    let ms = i64::try_from(ms?).ok()?;
    let at = jiff::Timestamp::from_millisecond(ms).ok()?;
    Some(at.to_string())
}

fn utc_or_unknown(ms: Option<u64>) -> String {
    utc(ms).unwrap_or_else(|| UNKNOWN.to_owned())
}

fn check_line(label: &str, check: Check, healthy: &str) -> String {
    let state = match check.state {
        CheckState::Unknown => UNKNOWN,
        CheckState::Pending => "läuft",
        CheckState::Ok => healthy,
        CheckState::Failed => "fehlgeschlagen",
    };
    let seen = utc(check.observed_at_ms).map_or_else(
        || "noch nicht beobachtet".to_owned(),
        |at| format!("letzte Beobachtung {at}"),
    );
    format!("    {label}: {state}, {seen}")
}

fn service_lines(out: &mut Vec<String>, service: &ServiceStatus) {
    out.push(format!("  {}", clean(&service.service)));
    for (label, check, healthy) in [
        ("Tor-Start", service.bootstrap, "bereit"),
        (
            "Dienstbeschreibung",
            service.descriptor,
            "veröffentlicht (kein Nachweis der Erreichbarkeit)",
        ),
        ("Erreichbarkeit", service.reachability, "zuletzt erreicht"),
        (
            "Angemeldete Verbindung",
            service.admission,
            "zuletzt angenommen",
        ),
        ("Anwendung", service.application, "zuletzt beantwortet"),
    ] {
        out.push(check_line(label, check, healthy));
    }
}

/// Nichts offen, wartend oder abgewiesen. Eine unbekannte Zahl ist nicht ruhig.
fn quiet(family: &FamilyStatus) -> bool {
    family.open == Some(0)
        && family.pending == Some(0)
        && family.refusals == Some(RefusalCounts::default())
}

fn family_line(family: &FamilyStatus) -> String {
    let refusals = family.refusals.map_or_else(
        || UNKNOWN.to_owned(),
        |counts| {
            format!(
                "Zulassung {}, Kapazität {}, nicht verfügbar {}, nicht angeboten {}, ungültig {}",
                counts.admission,
                counts.capacity,
                counts.unavailable,
                counts.unsupported,
                counts.invalid
            )
        },
    );
    format!(
        "  {}: offen {}, wartend {}, wartende Bytes {}, Wiederholungen {}; abgewiesen: {refusals}",
        clean(&family.family),
        number(family.open),
        number(family.pending),
        number(family.pending_bytes),
        number(family.retries),
    )
}

/// Zahlen einer versiegelten Warteschlange. Ablauf und Verzug fehlen auch
/// dann, wenn es nichts zu messen gibt.
fn queue_line(label: &str, queue: Option<&Value>) -> String {
    let Some(queue) = queue.filter(|queue| queue.is_object()) else {
        return format!("  {label}: {UNKNOWN}");
    };
    let field = |name: &str| queue.get(name).and_then(Value::as_u64);
    let missing = || "keine oder unbekannt".to_owned();
    let lag = |name: &str| field(name).map_or_else(missing, |ms| format!("{ms} ms"));
    format!(
        "  {label}: Nachrichten {}, Bytes {}, frühester Ablauf {}, Zustellverzug {}, \
         Quittungsverzug {}, Wiederholungen {}, Ablehnungen {}, ungewiss {}, abgelaufen {}",
        number(field("queued_messages")),
        number(field("queued_bytes")),
        utc(field("oldest_expires_at_ms")).unwrap_or_else(missing),
        lag("delivery_lag_ms"),
        lag("receipt_lag_ms"),
        number(field("retries")),
        number(field("refusals")),
        number(field("uncertain")),
        number(field("expired")),
    )
}

impl ConnectionReport {
    fn broker(&self) -> Option<&Value> {
        self.snapshot.as_ref()?.sealed_broker.as_ref()
    }

    /// Menschenlesbarer Bericht.
    fn text(&self) -> String {
        let mut out = Vec::new();
        if let Some(snapshot) = &self.snapshot {
            let since = utc_or_unknown(snapshot.counted_since_ms);
            out.push(format!(
                "Gateway: Status gelesen, Stand {}",
                utc_or_unknown(snapshot.observed_at_ms)
            ));
            if snapshot.services.is_empty() {
                out.push("Onion-Dienste: keine eingerichtet".to_owned());
            } else {
                out.push("Onion-Dienste:".to_owned());
                for service in &snapshot.services {
                    service_lines(&mut out, service);
                }
            }
            out.push(format!("Kanäle (gezählt seit {since}):"));
            let (rest, active): (Vec<_>, Vec<_>) =
                snapshot.families.iter().partition(|family| quiet(family));
            out.extend(active.into_iter().map(family_line));
            // Beendete Verbindungen werden nicht gezählt, nur Abweisungen.
            if !rest.is_empty() {
                out.push(format!(
                    "  übrige Kanäle: derzeit keine Verbindungen, keine Abweisungen seit {since}"
                ));
            }
        } else {
            out.push("Gateway: nicht erreichbar, alle Zustände unbekannt.".to_owned());
        }
        out.push("Versiegelte Nachrichten:".to_owned());
        out.push(match &self.sender {
            Some(queue) => queue_line("Absender", queue.as_ref()),
            None => "  Absender: nicht abgefragt (--sender-config angeben)".to_owned(),
        });
        self.broker_lines(&mut out);
        out.push(match &self.recipient {
            Some(queue) => queue_line("Empfänger", queue.as_ref()),
            None => "  Empfänger: nicht abgefragt (--recipient-config angeben)".to_owned(),
        });
        out.join("\n")
    }

    fn broker_lines(&self, out: &mut Vec<String>) {
        let mailboxes = self
            .broker()
            .and_then(|broker| broker.get("mailboxes"))
            .and_then(Value::as_array);
        let Some(mailboxes) = mailboxes else {
            out.push("  Postfächer: unbekannt oder nicht eingerichtet".to_owned());
            return;
        };
        if mailboxes.is_empty() {
            out.push("  Postfächer: keine eingerichtet".to_owned());
        }
        for mailbox in mailboxes {
            let position = number(mailbox.get("position").and_then(Value::as_u64));
            // Ein nicht lesbares Postfach trägt keine Zahlen.
            out.push(queue_line(
                &format!("Postfach {position}"),
                mailbox.get("queue"),
            ));
        }
    }

    /// Maschinenlesbarer Bericht; `null` heißt unbekannt oder nicht abgefragt.
    fn json(&self) -> Value {
        let snapshot = self.snapshot.as_ref();
        json!({
            "listener": if snapshot.is_some() { "running" } else { "unknown" },
            "observed_at_ms": snapshot.and_then(|snapshot| snapshot.observed_at_ms),
            "counted_since_ms": snapshot.and_then(|snapshot| snapshot.counted_since_ms),
            "services": snapshot.map(|snapshot| &snapshot.services),
            "families": snapshot.map(|snapshot| &snapshot.families),
            "sealed": {
                "sender": self.sender.as_ref().and_then(Option::as_ref),
                "broker": self.broker(),
                "recipient": self.recipient.as_ref().and_then(Option::as_ref),
            },
        })
    }
}

/// Schwere eines Problems.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Level {
    /// Der Listener startet nicht oder kann nicht arbeiten.
    Error,
    /// Läuft, ist aber unsicher, unvollständig oder verdächtig.
    Warning,
}

/// Ein Befund von `harw node status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Problem {
    pub(crate) level: Level,
    pub(crate) message: String,
}

/// Rechte und Existenz einer Zustandsdatei.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileView {
    pub(crate) path: PathBuf,
    pub(crate) exists: bool,
    /// Unix-Modus (`& 0o777`); `None` ohne Datei oder auf Nicht-Unix.
    pub(crate) mode: Option<u32>,
}

impl FileView {
    fn of(path: PathBuf) -> Self {
        let meta = std::fs::metadata(&path);
        let exists = meta.is_ok();
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt as _;
            meta.ok().map(|m| m.permissions().mode() & 0o777)
        };
        #[cfg(not(unix))]
        let mode = None;
        Self { path, exists, mode }
    }

    /// Schreibbar für Gruppe oder alle.
    pub(crate) fn loosely_writable(&self) -> bool {
        self.mode.is_some_and(|mode| mode & 0o022 != 0)
    }

    fn describe(&self) -> String {
        match (self.exists, self.mode) {
            (false, _) => "nicht vorhanden".to_owned(),
            (true, Some(mode)) => format!("Modus {mode:04o}"),
            (true, None) => "vorhanden".to_owned(),
        }
    }
}

/// Der Zustand für `harw node status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatusReport {
    pub(crate) remote_dir: PathBuf,
    /// `None`, wenn die Konfiguration nicht ladbar war.
    pub(crate) listener: Option<SessionListenerSection>,
    /// `Some(true)` bei Loopback-Bind; `None`, wenn die Adresse nicht parst.
    pub(crate) bind_loopback: Option<bool>,
    pub(crate) registry: FileView,
    pub(crate) peers: FileView,
    pub(crate) pinned_peers: usize,
    pub(crate) devices_active: usize,
    pub(crate) devices_revoked: usize,
    pub(crate) problems: Vec<Problem>,
}

/// Sammelt den Zustand. `section` ist die geladene `[session_listener]`-
/// Sektion; `config_error` der Grund, falls sie nicht ladbar war.
pub(crate) fn status(
    section: Option<&SessionListenerSection>,
    config_error: Option<String>,
    remote_dir: &Path,
) -> StatusReport {
    let mut problems = Vec::new();
    let mut add = |level, message: String| problems.push(Problem { level, message });

    if let Some(error) = config_error {
        add(
            Level::Error,
            format!("Konfiguration nicht ladbar, [session_listener] unbekannt: {error}"),
        );
    }

    let enabled = section.is_some_and(|s| s.enabled);
    let bind_loopback = section.filter(|section| !section.onion_only).and_then(|s| {
        s.listen
            .parse::<std::net::SocketAddr>()
            .ok()
            .map(|addr| addr.ip().is_loopback())
    });
    if let Some(s) = section {
        let prefix = if enabled {
            ""
        } else {
            "(Listener ist deaktiviert) "
        };
        // Die Startregeln des Gateways: bei aktivem Listener die volle Planung,
        // sonst nur Adresse und Tier (node_id ist dann noch nicht nötig).
        let check = if enabled {
            plan(s).map(|_| ())
        } else {
            resolve_listen(s)
                .map(|_| ())
                .and_then(|()| parse_tier(&s.tier).map(|_| ()))
        };
        if let Err(error) = check {
            add(
                if enabled {
                    Level::Error
                } else {
                    Level::Warning
                },
                format!("{prefix}{error}"),
            );
        }
        if enabled && bind_loopback == Some(false) && s.allow_non_loopback {
            add(
                Level::Warning,
                format!(
                    "Listener bindet an `{}` (nicht Loopback) und ist damit von außen erreichbar.",
                    s.listen
                ),
            );
        }
    }

    // Registry.
    let registry_file = FileView::of(remote_dir.join(REGISTRY_FILE));
    let registry = DeviceRegistry::new(remote_dir);
    let (records, rejected) = match registry.scan() {
        Ok(scan) => (scan.records, scan.rejected),
        Err(error) => {
            add(
                Level::Error,
                format!("Geräte-Registry nicht lesbar: {error}"),
            );
            (Vec::new(), Vec::new())
        }
    };
    let devices_active = records.iter().filter(|r| !r.revoked).count();
    let devices_revoked = records.len() - devices_active;
    if registry_file.loosely_writable() {
        add(
            Level::Warning,
            format!(
                "{} ist für Gruppe/Alle schreibbar ({}); jede schreibberechtigte Person kann Geräte freischalten. Empfohlen: chmod 600.",
                registry_file.path.display(),
                registry_file.describe()
            ),
        );
    }
    for line in &rejected {
        add(
            Level::Warning,
            format!(
                "{REGISTRY_FILE} Zeile {} wird vom Parser verworfen und gewährt nichts: {}",
                line.line,
                clean(&line.text).chars().take(80).collect::<String>()
            ),
        );
    }
    for (what, ids) in [
        (
            "node_id",
            records
                .iter()
                .map(|r| r.node_id.as_str())
                .collect::<Vec<_>>(),
        ),
        (
            "Gerät",
            records
                .iter()
                .map(|r| r.device.as_str())
                .collect::<Vec<_>>(),
        ),
    ] {
        let mut seen: Vec<&str> = Vec::new();
        for id in &ids {
            if ids.iter().filter(|other| *other == id).count() > 1 && !seen.contains(id) {
                seen.push(id);
                add(
                    Level::Warning,
                    format!(
                        "{what} '{}' kommt mehrfach in {REGISTRY_FILE} vor; mehrdeutige Einträge werden abgelehnt.",
                        clean(id)
                    ),
                );
            }
        }
    }
    if enabled && devices_active == 0 {
        add(
            Level::Warning,
            "Kein aktives Gerät enrollt: niemand kann sich verbinden.".to_owned(),
        );
    }
    if let Some(device) = section.and_then(|s| s.approval_device.as_deref()) {
        match records.iter().find(|r| r.device.as_str() == device) {
            None => add(
                Level::Warning,
                format!(
                    "approval_device '{}' ist nicht enrollt. Dieses Gerät kann keine Freigaben bestätigen.",
                    clean(device)
                ),
            ),
            Some(r) if r.revoked => add(
                Level::Warning,
                format!(
                    "approval_device '{}' ist widerrufen. Dieses Gerät kann keine Freigaben bestätigen.",
                    clean(device)
                ),
            ),
            Some(r) if !r.approve_optin => add(
                Level::Warning,
                format!(
                    "approval_device '{}' hat kein `approve`-Opt-in in {REGISTRY_FILE}. Dieses Gerät kann keine Freigaben bestätigen.",
                    clean(device)
                ),
            ),
            Some(_) => {}
        }
    }

    // Peers.
    let peers_file = FileView::of(remote_dir.join(PEERS_FILE));
    let (pinned_peers, skipped) = match std::fs::read_to_string(&peers_file.path) {
        Ok(text) => {
            let (peers, skipped) = parse_peers(&text);
            (peers.len(), skipped)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (0, 0),
        Err(error) => {
            add(Level::Error, format!("{PEERS_FILE} nicht lesbar: {error}"));
            (0, 0)
        }
    };
    if peers_file.loosely_writable() {
        add(
            Level::Warning,
            format!(
                "{} ist für Gruppe/Alle schreibbar ({}); jede schreibberechtigte Person kann Schlüssel pinnen. Empfohlen: chmod 600.",
                peers_file.path.display(),
                peers_file.describe()
            ),
        );
    }
    if skipped > 0 {
        add(
            Level::Warning,
            format!("{skipped} Zeile(n) in {PEERS_FILE} sind ungültig und werden ignoriert."),
        );
    }
    if enabled && pinned_peers == 0 {
        add(
            Level::Warning,
            format!(
                "Kein Peer-Schlüssel in {PEERS_FILE} gepinnt: kein Gerät kann sich authentifizieren."
            ),
        );
    }

    StatusReport {
        remote_dir: remote_dir.to_path_buf(),
        listener: section.cloned(),
        bind_loopback,
        registry: registry_file,
        peers: peers_file,
        pinned_peers,
        devices_active,
        devices_revoked,
        problems,
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "ja" } else { "nein" }
}

fn level_name(level: Level) -> &'static str {
    match level {
        Level::Error => "Fehler",
        Level::Warning => "Warnung",
    }
}

impl StatusReport {
    /// Menschenlesbarer Bericht.
    pub(crate) fn text(&self) -> String {
        let mut out = vec!["[session_listener]".to_owned()];
        match &self.listener {
            Some(s) => {
                let bind = match self.bind_loopback {
                    Some(true) => "ja",
                    Some(false) => "nein (von außen erreichbar)",
                    None => "unbekannt (Adresse nicht lesbar)",
                };
                out.push(format!("  enabled:            {}", yes_no(s.enabled)));
                out.push(format!("  listen:             {}", clean(&s.listen)));
                out.push(format!("  loopback:           {bind}"));
                out.push(format!(
                    "  allow_non_loopback: {}",
                    yes_no(s.allow_non_loopback)
                ));
                out.push(format!(
                    "  node_id:            {}",
                    s.node_id.as_deref().map_or("-".to_owned(), clean)
                ));
                out.push(format!("  tier:               {}", clean(&s.tier)));
                out.push(format!(
                    "  approval_device:    {}",
                    s.approval_device.as_deref().map_or("-".to_owned(), clean)
                ));
            }
            None => out.push("  (nicht ladbar)".to_owned()),
        }
        out.push(String::new());
        out.push(format!("Zustand: {}", self.remote_dir.display()));
        out.push(format!(
            "  {REGISTRY_FILE}: {} ({})",
            self.registry.path.display(),
            self.registry.describe()
        ));
        out.push(format!(
            "  {PEERS_FILE}:   {} ({}, gepinnte Peers: {})",
            self.peers.path.display(),
            self.peers.describe(),
            self.pinned_peers
        ));
        out.push(format!(
            "  Geräte: {} aktiv, {} widerrufen",
            self.devices_active, self.devices_revoked
        ));
        out.push(
            "  Node-Schlüssel (Auth-Hub): wird hier nicht geprüft (kommt mit `harw node doctor`)"
                .to_owned(),
        );
        out.push(String::new());
        if self.problems.is_empty() {
            out.push("Probleme: keine".to_owned());
        } else {
            out.push(format!("Probleme ({}):", self.problems.len()));
            for p in &self.problems {
                out.push(format!("  - {}: {}", level_name(p.level), p.message));
            }
        }
        out.join("\n")
    }

    /// Maschinenlesbarer Bericht.
    pub(crate) fn json(&self) -> serde_json::Value {
        let file = |f: &FileView| {
            json!({
                "path": f.path,
                "exists": f.exists,
                "mode": f.mode.map(|m| format!("{m:04o}")),
                "group_or_world_writable": f.loosely_writable(),
            })
        };
        let listener = self.listener.as_ref().map(|s| {
            json!({
                "enabled": s.enabled,
                "listen": s.listen,
                "loopback": self.bind_loopback,
                "allow_non_loopback": s.allow_non_loopback,
                "node_id": s.node_id,
                "tier": s.tier,
                "approval_device": s.approval_device,
            })
        });
        json!({
            "session_listener": listener,
            "state_dir": self.remote_dir,
            "registry": file(&self.registry),
            "peers": file(&self.peers),
            "pinned_peers": self.pinned_peers,
            "devices": { "active": self.devices_active, "revoked": self.devices_revoked },
            "problems": self.problems.iter().map(|p| json!({
                "level": match p.level { Level::Error => "error", Level::Warning => "warning" },
                "message": p.message,
            })).collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    const REGISTRY: &str = "node-a|dev-1|acme|observer|active|phone\n\
        node-b|dev-2|acme|operator|revoked|old\n\
        broken line\n";

    fn dir_with(registry: Option<&str>, peers: Option<&str>) -> TestResult<tempfile::TempDir> {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        if let Some(text) = registry {
            std::fs::write(dir.path().join(REGISTRY_FILE), text).map_err(ctx("registry"))?;
        }
        if let Some(text) = peers {
            std::fs::write(dir.path().join(PEERS_FILE), text).map_err(ctx("peers"))?;
        }
        Ok(dir)
    }

    fn enabled(listen: &str, allow: bool) -> SessionListenerSection {
        SessionListenerSection {
            enabled: true,
            listen: listen.to_owned(),
            allow_non_loopback: allow,
            node_id: Some("gateway-a".to_owned()),
            ..SessionListenerSection::default()
        }
    }

    fn messages(report: &StatusReport) -> String {
        report
            .problems
            .iter()
            .map(|p| p.message.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn default_state_has_no_files_and_is_disabled_loopback() -> TestResult {
        let dir = dir_with(None, None)?;
        let report = status(Some(&SessionListenerSection::default()), None, dir.path());
        assert_eq!(report.bind_loopback, Some(true));
        assert_eq!((report.devices_active, report.devices_revoked), (0, 0));
        assert!(!report.registry.exists && !report.peers.exists);
        assert!(report.problems.is_empty(), "{:?}", report.problems);
        assert!(report.text().contains("Probleme: keine"));
        assert!(report.text().contains("enabled:            nein"));
        Ok(())
    }

    #[test]
    fn counts_devices_and_reports_the_broken_registry_line() -> TestResult {
        let dir = dir_with(Some(REGISTRY), None)?;
        let report = status(Some(&SessionListenerSection::default()), None, dir.path());
        assert_eq!((report.devices_active, report.devices_revoked), (1, 1));
        let text = messages(&report);
        assert!(text.contains("Zeile 3"), "{text}");
        assert_eq!(report.json()["devices"]["revoked"], json!(1));
        Ok(())
    }

    #[test]
    fn a_non_loopback_bind_is_detected() -> TestResult {
        let dir = dir_with(Some(REGISTRY), None)?;
        // Opt-in given: it starts, but it is flagged as reachable from outside.
        let open = status(Some(&enabled("0.0.0.0:7443", true)), None, dir.path());
        assert_eq!(open.bind_loopback, Some(false));
        assert!(messages(&open).contains("von außen erreichbar"));
        assert!(open.text().contains("nein (von außen erreichbar)"));
        // No opt-in: the gateway would refuse to start.
        let refused = status(Some(&enabled("0.0.0.0:7443", false)), None, dir.path());
        assert!(
            refused
                .problems
                .iter()
                .any(|p| p.level == Level::Error && p.message.contains("allow_non_loopback"))
        );
        // Loopback is not flagged.
        let local = status(Some(&enabled("127.0.0.1:7443", false)), None, dir.path());
        assert_eq!(local.bind_loopback, Some(true));
        assert!(!messages(&local).contains("von außen"));
        Ok(())
    }

    #[test]
    fn enabled_without_node_id_is_an_error_but_disabled_is_not() -> TestResult {
        let dir = dir_with(None, None)?;
        let mut section = enabled("127.0.0.1:7443", false);
        section.node_id = None;
        let report = status(Some(&section), None, dir.path());
        assert!(
            report
                .problems
                .iter()
                .any(|p| p.level == Level::Error && p.message.contains("node_id"))
        );
        section.enabled = false;
        assert!(status(Some(&section), None, dir.path()).problems.is_empty());
        Ok(())
    }

    #[test]
    fn an_unloadable_config_is_a_reported_problem() -> TestResult {
        let dir = dir_with(None, None)?;
        let report = status(None, Some("kaputt".to_owned()), dir.path());
        assert!(report.listener.is_none());
        assert!(messages(&report).contains("kaputt"));
        assert_eq!(report.json()["session_listener"], json!(null));
        Ok(())
    }

    #[test]
    fn approval_device_must_be_enrolled_active_and_opted_in() -> TestResult {
        let dir = dir_with(Some(REGISTRY), None)?;
        for (device, needle) in [
            ("ghost", "nicht enrollt"),
            ("dev-2", "widerrufen"),
            ("dev-1", "approve"),
        ] {
            let mut section = enabled("127.0.0.1:7443", false);
            section.approval_device = Some(device.to_owned());
            let report = status(Some(&section), None, dir.path());
            assert!(
                messages(&report).contains(needle),
                "{device}: {}",
                messages(&report)
            );
            assert!(messages(&report).contains("Dieses Gerät kann keine Freigaben bestätigen"));
            assert!(!messages(&report).contains("bleiben geparkt"));
        }
        Ok(())
    }

    #[test]
    fn duplicates_are_reported() -> TestResult {
        let dir = dir_with(
            Some("n|dup|t|observer|active|a\nm|dup|t|observer|active|b\n"),
            None,
        )?;
        let report = status(Some(&SessionListenerSection::default()), None, dir.path());
        assert!(messages(&report).contains("Gerät 'dup' kommt mehrfach"));
        Ok(())
    }

    #[test]
    fn peers_are_counted_and_bad_lines_flagged() -> TestResult {
        let key = "ab".repeat(1952);
        let peers = format!("phone|{key}\nnonsense\n");
        let dir = dir_with(Some(REGISTRY), Some(&peers))?;
        let report = status(Some(&enabled("127.0.0.1:7443", false)), None, dir.path());
        assert_eq!(report.pinned_peers, 1);
        assert!(messages(&report).contains("1 Zeile(n) in node-peers.conf"));
        // Enabled with no pins at all.
        let empty = dir_with(Some(REGISTRY), None)?;
        let none = status(Some(&enabled("127.0.0.1:7443", false)), None, empty.path());
        assert!(messages(&none).contains("Kein Peer-Schlüssel"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn group_or_world_writable_files_are_flagged() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = dir_with(Some(REGISTRY), Some("# none\n"))?;
        let set = |name: &str, mode: u32| -> TestResult {
            std::fs::set_permissions(dir.path().join(name), std::fs::Permissions::from_mode(mode))
                .map_err(ctx("chmod"))
        };
        set(REGISTRY_FILE, 0o600)?;
        set(PEERS_FILE, 0o600)?;
        let tight = status(Some(&SessionListenerSection::default()), None, dir.path());
        assert_eq!(tight.registry.mode, Some(0o600));
        assert!(!messages(&tight).contains("schreibbar"));

        set(REGISTRY_FILE, 0o666)?;
        set(PEERS_FILE, 0o620)?;
        let loose = status(Some(&SessionListenerSection::default()), None, dir.path());
        let text = messages(&loose);
        assert!(
            text.contains("node-devices.conf ist für Gruppe/Alle schreibbar"),
            "{text}"
        );
        assert!(
            text.contains("node-peers.conf ist für Gruppe/Alle schreibbar"),
            "{text}"
        );
        assert_eq!(
            loose.json()["registry"]["group_or_world_writable"],
            json!(true)
        );
        assert_eq!(loose.json()["registry"]["mode"], json!("0666"));
        // Readable-by-others alone is not a "writable" warning.
        set(REGISTRY_FILE, 0o644)?;
        set(PEERS_FILE, 0o644)?;
        let readable = status(Some(&SessionListenerSection::default()), None, dir.path());
        assert!(!messages(&readable).contains("schreibbar"));
        Ok(())
    }

    fn filled_report() -> ConnectionReport {
        let seen = |state| Check {
            state,
            observed_at_ms: Some(1_767_312_000_000),
        };
        ConnectionReport {
            snapshot: Some(ConnectionSnapshot {
                observed_at_ms: Some(1_767_312_000_000),
                counted_since_ms: Some(1_767_312_000_000),
                services: vec![ServiceStatus {
                    service: "client".to_owned(),
                    bootstrap: seen(CheckState::Ok),
                    descriptor: seen(CheckState::Ok),
                    ..ServiceStatus::default()
                }],
                families: vec![
                    FamilyStatus {
                        family: "session".to_owned(),
                        open: Some(2),
                        pending: Some(0),
                        refusals: Some(RefusalCounts {
                            admission: 3,
                            ..RefusalCounts::default()
                        }),
                        ..FamilyStatus::default()
                    },
                    FamilyStatus {
                        family: "files".to_owned(),
                        open: Some(0),
                        pending: Some(0),
                        refusals: Some(RefusalCounts::default()),
                        ..FamilyStatus::default()
                    },
                    FamilyStatus {
                        family: "library".to_owned(),
                        ..FamilyStatus::default()
                    },
                ],
                sealed_broker: Some(json!({"mailboxes": [
                    {"position": 1, "storage": "opened", "queue": {
                        "queued_messages": 4, "queued_bytes": 512,
                        "oldest_expires_at_ms": 1_767_312_000_000_u64,
                        "delivery_lag_ms": 7, "receipt_lag_ms": null,
                        "retries": null, "refusals": 1, "uncertain": 0, "expired": 0,
                    }},
                    {"position": 2, "storage": "unavailable"},
                ]})),
            }),
            sender: Some(None),
            recipient: None,
        }
    }

    #[test]
    fn a_missing_listener_is_unknown_and_never_empty() {
        let report = ConnectionReport {
            snapshot: None,
            sender: None,
            recipient: None,
        };
        let json = report.json();
        assert_eq!(json["listener"], json!("unknown"));
        for name in ["observed_at_ms", "counted_since_ms", "services", "families"] {
            assert_eq!(json.get(name), Some(&Value::Null), "{name}");
        }
        assert_eq!(
            json["sealed"],
            json!({"sender": null, "broker": null, "recipient": null})
        );
        let text = report.text();
        assert!(text.contains("alle Zustände unbekannt"), "{text}");
        assert!(text.contains("nicht abgefragt (--sender-config"), "{text}");
        assert!(!text.contains("bereit"), "{text}");
        assert!(!text.contains("veröffentlicht"), "{text}");
    }

    #[test]
    fn a_published_service_stays_unproven_and_unknown_is_never_zero() {
        let report = filled_report();
        let text = report.text();
        for expected in [
            "Dienstbeschreibung: veröffentlicht (kein Nachweis der Erreichbarkeit), \
             letzte Beobachtung 2026-01-02T00:00:00Z",
            "Erreichbarkeit: unbekannt, noch nicht beobachtet",
            "session: offen 2, wartend 0, wartende Bytes unbekannt, Wiederholungen unbekannt",
            "Zulassung 3",
            "library: offen unbekannt",
            "Absender: unbekannt",
            "Postfach 1: Nachrichten 4, Bytes 512",
            "Zustellverzug 7 ms, Quittungsverzug keine oder unbekannt",
            "Postfach 2: unbekannt",
        ] {
            assert!(text.contains(expected), "{expected}\n{text}");
        }
        assert!(!text.contains("files:"), "{text}");
        let json = report.json();
        assert_eq!(json["listener"], json!("running"));
        assert_eq!(
            json["services"][0]["reachability"]["state"],
            json!("unknown")
        );
        assert_eq!(json["families"][0]["pending_bytes"], Value::Null);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn connections_come_from_the_socket_and_name_no_place() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .map_err(ctx("chmod"))?;
        assert_eq!(fetch(dir.path()).await, None);
        let mut report = filled_report();
        let served = report.snapshot.clone().unwrap_or_default();
        let answer = served.clone();
        let server =
            crate::session_listener::StatusServer::start(dir.path(), move || answer.clone())
                .map_err(ctx("status server"))?;
        report.snapshot = fetch(dir.path()).await;
        assert_eq!(report.snapshot, Some(served));
        drop(server);
        assert_eq!(fetch(dir.path()).await, None);
        let place = dir.path().display().to_string();
        for output in [report.text(), report.json().to_string()] {
            assert!(!output.contains(".onion"), "{output}");
            assert!(!output.contains(&place), "{output}");
        }
        Ok(())
    }

    #[test]
    fn run_connections_without_a_gateway_succeeds() -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("temp home"))?;
        let global = GlobalArgs {
            home: Some(home.path().to_path_buf()),
            ..GlobalArgs::default()
        };
        let action = NodeAction::Connections {
            sender_config: None,
            recipient_config: None,
        };
        run(&global, action).map_err(TestError::Unexpected)
    }

    #[test]
    fn run_status_works_against_a_temp_home() -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("temp home"))?;
        let global = GlobalArgs {
            home: Some(home.path().to_path_buf()),
            ..GlobalArgs::default()
        };
        run(&global, NodeAction::Status).map_err(TestError::Unexpected)
    }
}
