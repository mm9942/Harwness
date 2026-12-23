//! `harw device …`: die enrollten Geräte des Own-Cloud-Listeners verwalten
//! (PL-94, Zyklus N1). Hier stehen `list`, `set-tier` und `revoke`; Anfragen
//! auf Gerätezugang und neue Geräte liegen in den Untermodulen.
//!
//! # Beschreibung
//! Dünne CLI-Schicht über [`harw_node_listener::DeviceRegistry`]
//! (`node-devices.conf` unter `<profil>/session-host/remote/`, dasselbe
//! Verzeichnis wie `harw gateway`). Geschrieben wird nie per Hand-Parsing,
//! sondern über `set_tier`/`mark_revoked` der Registry (atomar, Modus 0600).
//! Der Listener liest die Datei bei jedem Handshake neu; die Ladelogik
//! bleibt fail-closed — Zeilen, die der Parser verwirft, gewähren weiterhin
//! nichts und werden hier nur sichtbar gemacht.
//!
//! # Fehler
//! Deutsche `String`-Fehler; bei einem Fehler wird nichts geschrieben.

use std::path::Path;

use harw_node_listener::{DeviceRecord, DeviceRegistry, RejectedLine, TierChangeError};
use harw_types::{DeviceId, PermissionTier};
use serde_json::json;

use crate::cli::{DeviceAction, DeviceTier, GlobalArgs};
use crate::output::{Printer, render_table};

#[cfg(all(target_os = "linux", feature = "onion"))]
mod add;
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) mod code;
#[cfg(all(target_os = "linux", feature = "onion"))]
mod console;
#[cfg(all(target_os = "linux", feature = "onion"))]
mod gate;
#[cfg(all(target_os = "linux", feature = "onion"))]
mod menu;
#[cfg(all(test, target_os = "linux", feature = "onion"))]
mod request_tests;
#[cfg(all(target_os = "linux", feature = "onion"))]
mod requests;
#[cfg(all(target_os = "linux", feature = "onion"))]
mod words;

/// Längste Zeichenzahl einer verworfenen Zeile in der Warnung.
const MAX_WARNING_CHARS: usize = 120;

/// Führt `harw device …` aus.
///
/// # Errors
/// Ein deutscher Fehlertext bei nicht auflösbarem Home, unlesbarer oder
/// nicht schreibbarer Registry, unbekanntem/mehrdeutigem/widerrufenem Gerät
/// oder fehlendem `--yes-owner`. Die Befehle zu Anfragen und neuen Geräten
/// antworten in der eingestellten Sprache.
pub(crate) fn run(g: &GlobalArgs, action: DeviceAction) -> Result<(), String> {
    let home = crate::home::resolve_home(g.home.clone())?;
    let dir = crate::session_serve_remote::remote_state_dir(&home)?;
    let printer = Printer::new(g.output());
    match action {
        DeviceAction::List => {
            let report = list(&dir)?;
            #[cfg(all(target_os = "linux", feature = "onion"))]
            let report = report.with_accesses(&home);
            for warning in report.warnings() {
                eprintln!("{warning}");
            }
            printer.value(&report.text(), report.json())
        }
        DeviceAction::SetTier {
            device,
            tier,
            yes_owner,
        } => {
            let outcome = set_tier(&dir, &device, tier_of(tier), yes_owner)?;
            printer.value(&outcome.text(), outcome.json())
        }
        DeviceAction::Revoke { device } => {
            let outcome = revoke(&dir, &device)?;
            printer.value(&outcome.text(), outcome.json())
        }
        #[cfg(all(target_os = "linux", feature = "onion"))]
        DeviceAction::Requests => requests::show(g, &home, &dir),
        #[cfg(all(target_os = "linux", feature = "onion"))]
        DeviceAction::Approve {
            id,
            duration,
            until_revoked,
            confirm,
        } => {
            use harw_protocol::device_access::Term;

            let term = match (duration, until_revoked) {
                (Some(seconds), false) => Some(Term::Seconds(seconds)),
                (None, true) => Some(Term::UntilRevoked),
                _ => None,
            };
            requests::approve(g, &home, &dir, id.as_deref(), term, confirm.as_deref())
        }
        #[cfg(all(target_os = "linux", feature = "onion"))]
        DeviceAction::Refuse { id } => requests::refuse(g, &home, &dir, &id),
        #[cfg(all(target_os = "linux", feature = "onion"))]
        DeviceAction::Add { file } => add::run(g, &home, &dir, file.as_deref()),
        #[cfg(all(target_os = "linux", feature = "onion"))]
        DeviceAction::Join { name, label, file } => {
            use crate::attach_cmd::join::{JoinArgs, run};
            run(g, &home, JoinArgs { name, label, file })
        }
    }
}

/// Der `ValueEnum` der Grammatik als Berechtigungsstufe.
pub(crate) fn tier_of(tier: DeviceTier) -> PermissionTier {
    match tier {
        DeviceTier::Observer => PermissionTier::Observer,
        DeviceTier::Operator => PermissionTier::Operator,
        DeviceTier::Maintainer => PermissionTier::Maintainer,
        DeviceTier::Owner => PermissionTier::Owner,
    }
}

/// Name der Stufe, wie ihn die Registry-Datei schreibt.
pub(crate) fn tier_name(tier: PermissionTier) -> &'static str {
    match tier {
        PermissionTier::Observer => "observer",
        PermissionTier::Operator => "operator",
        PermissionTier::Maintainer => "maintainer",
        PermissionTier::Owner => "owner",
    }
}

/// Ersetzt Steuerzeichen (z. B. ANSI-Escapes aus einem Label) durch `?`, damit
/// eine Registry-Zeile das Terminal nicht steuern kann.
pub(crate) fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

fn parse_device(raw: &str) -> Result<DeviceId, String> {
    DeviceId::try_from_str(raw)
        .map_err(|error| format!("Ungültige Geräte-ID '{}': {error}", clean(raw)))
}

/// Wann eine Rolle oder ein Zugang endet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Until {
    Revoked,
    /// Unix-Sekunden, auch vergangene.
    At(i64),
    /// Das gespeicherte Ende ist nicht lesbar.
    Unknown,
}

impl Until {
    /// Das Ende der Rolle; eine Owner-Rolle hat keins.
    fn of_role(registry: &DeviceRegistry, record: &DeviceRecord) -> Self {
        if record.tier == PermissionTier::Owner {
            return Self::Revoked;
        }
        match registry.role_end(&record.device) {
            Ok(None) => Self::Revoked,
            Ok(Some(unix)) => Self::At(unix),
            Err(_) => Self::Unknown,
        }
    }

    fn time(self) -> Option<jiff::Timestamp> {
        match self {
            Self::At(unix) => jiff::Timestamp::from_second(unix).ok(),
            Self::Revoked | Self::Unknown => None,
        }
    }

    fn past(self) -> bool {
        matches!(self, Self::At(unix) if unix <= jiff::Timestamp::now().as_second())
    }

    fn text(self) -> String {
        if self == Self::Revoked {
            return "bis zum Widerruf".to_owned();
        }
        self.time().map_or_else(
            || "unbekannt".to_owned(),
            |time| {
                let time = time.strftime("%Y-%m-%d %H:%M UTC");
                if self.past() {
                    format!("{time} (beendet)")
                } else {
                    time.to_string()
                }
            },
        )
    }

    fn json(self) -> serde_json::Value {
        let at = self.time().map(|time| time.to_string());
        let state = match self {
            Self::Revoked => "until_revoked",
            Self::At(_) if at.is_some() => "at",
            Self::At(_) | Self::Unknown => "unknown",
        };
        json!({ "state": state, "at": at })
    }
}

/// Der gespeicherte Zugang eines Geräts zu einem Assistenten.
#[derive(Debug)]
#[cfg_attr(
    not(all(target_os = "linux", feature = "onion")),
    allow(dead_code, reason = "nur mit Onion lesbar")
)]
struct AssistantEnd {
    device: String,
    instance: String,
    name: String,
    end: Until,
    /// Der Zugang ist jetzt nutzbar.
    current: bool,
}

/// Ergebnis von `harw device list`.
#[derive(Debug)]
pub(crate) struct ListReport {
    path: String,
    records: Vec<DeviceRecord>,
    rejected: Vec<RejectedLine>,
    /// Vollständige hexadezimale Schlüssel-Fingerabdrücke aus `node-peers.conf`, je node_id.
    fingerprints: std::collections::BTreeMap<String, String>,
    /// Nicht widerrufene Einträge, deren Rolle beendet ist.
    ended: Vec<DeviceRecord>,
    /// Je Eintrag von `records` das Ende der Rolle.
    role_ends: Vec<Until>,
    /// `None`, wenn die Assistentenzugänge nicht gelesen wurden.
    accesses: Option<Vec<AssistantEnd>>,
    /// Kein Assistent fehlt in `accesses`.
    accesses_complete: bool,
}

/// Liest die Registry unter `remote_dir` samt verworfener Zeilen.
///
/// # Errors
/// Ein Fehlertext, wenn die Datei existiert, aber nicht lesbar ist.
pub(crate) fn list(remote_dir: &Path) -> Result<ListReport, String> {
    let registry = DeviceRegistry::new(remote_dir);
    let scan = registry
        .scan()
        .map_err(|error| format!("Geräte-Registry nicht lesbar: {error}"))?;
    // Optional: eine fehlende oder unlesbare Peers-Datei ist hier kein Fehler.
    let fingerprints =
        std::fs::read_to_string(remote_dir.join(crate::session_listener::PEERS_FILE))
            .map(|text| {
                crate::session_listener::peer_key_fingerprints(&text)
                    .into_iter()
                    .map(|(node, key)| (node, blake3::Hash::from_bytes(key).to_hex().to_string()))
                    .collect()
            })
            .unwrap_or_default();
    let role_ends = scan
        .records
        .iter()
        .map(|record| Until::of_role(&registry, record))
        .collect();
    Ok(ListReport {
        path: registry.path().display().to_string(),
        records: scan.records,
        rejected: scan.rejected,
        fingerprints,
        ended: scan.expired,
        role_ends,
        accesses: None,
        accesses_complete: false,
    })
}

impl ListReport {
    /// Ergänzt die Assistentenzugänge. Jeder Fehler lässt sie unbekannt; die
    /// Liste selbst bleibt nutzbar.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    fn with_accesses(mut self, home: &Path) -> Self {
        use harw_protocol::device_access::{DecidedBy, End};

        let stored = crate::device_access::LocalOwner::open(home, DecidedBy::Local)
            .and_then(|owner| owner.accesses());
        if let Ok(stored) = stored {
            self.accesses_complete = stored.complete;
            self.accesses = Some(
                stored
                    .rows
                    .into_iter()
                    .map(|row| AssistantEnd {
                        device: row.device.as_str().to_owned(),
                        instance: row.access.instance.as_str().to_owned(),
                        name: row.access.name,
                        end: match row.end {
                            End::At(unix) => Until::At(unix),
                            End::UntilRevoked => Until::Revoked,
                        },
                        current: row.current,
                    })
                    .collect(),
            );
        }
        self
    }

    fn is_ended(&self, record: &DeviceRecord) -> bool {
        self.ended.contains(record)
    }

    fn accesses_of<'a>(
        &'a self,
        device: &'a DeviceId,
    ) -> Option<impl Iterator<Item = &'a AssistantEnd>> {
        self.accesses.as_ref().map(|rows| {
            rows.iter()
                .filter(move |access| access.device == device.as_str())
        })
    }

    fn access_text(&self, device: &DeviceId) -> String {
        let Some(rows) = self.accesses_of(device) else {
            return "unbekannt".to_owned();
        };
        let mut shown: Vec<String> = rows
            .map(|access| {
                let rests = if access.current || access.end.past() {
                    ""
                } else {
                    " (ruht)"
                };
                format!("{}: {}{rests}", clean(&access.name), access.end.text())
            })
            .collect();
        if !self.accesses_complete {
            shown.push("unvollständig".to_owned());
        }
        if shown.is_empty() {
            "-".to_owned()
        } else {
            shown.join("; ")
        }
    }

    fn short_fingerprint(&self, node: &str) -> Option<String> {
        self.fingerprints
            .get(node)
            .map(|digest| format!("blake3:{digest:.16}"))
    }

    /// Eine Warnung je vom Parser verworfener Zeile (mit Zeilennummer).
    pub(crate) fn warnings(&self) -> Vec<String> {
        self.rejected
            .iter()
            .map(|line| {
                let shown: String = clean(&line.text).chars().take(MAX_WARNING_CHARS).collect();
                format!(
                    "Warnung: {} Zeile {} wird vom Parser verworfen und gewährt nichts: {shown}",
                    self.path, line.line
                )
            })
            .collect()
    }

    /// Tabelle (oder Hinweis bei leerer Registry).
    pub(crate) fn text(&self) -> String {
        if self.records.is_empty() {
            return format!("Keine Geräte enrollt ({}).", self.path);
        }
        let rows: Vec<Vec<String>> = self
            .records
            .iter()
            .zip(&self.role_ends)
            .map(|(r, role_end)| {
                vec![
                    clean(r.device.as_str()),
                    clean(r.node_id.as_str()),
                    clean(r.tenant.as_str()),
                    tier_name(r.tier).to_owned(),
                    match role_end {
                        // Bei unlesbarem Ende gewährt der Listener nichts.
                        Until::Unknown if self.is_ended(r) => "unbekannt",
                        _ if self.is_ended(r) => "beendet",
                        _ => status_name(r),
                    }
                    .to_owned(),
                    clean(&r.label),
                    self.short_fingerprint(r.node_id.as_str())
                        .unwrap_or_else(|| "-".to_owned()),
                    role_end.text(),
                    self.access_text(&r.device),
                ]
            })
            .collect();
        render_table(
            &[
                "DEVICE",
                "NODE_ID",
                "TENANT",
                "TIER",
                "STATUS",
                "LABEL",
                "FINGERPRINT",
                "ROLLE BIS",
                "ZUGANG BIS",
            ],
            &rows,
        )
        .trim_end()
        .to_owned()
    }

    /// `{"registry", "devices": [...], "rejected_lines": [...]}`. `status` bleibt
    /// bei einem beendeten Gerät `active`; `ended` sagt, dass seine Rolle nichts
    /// mehr gewährt, auch wegen eines unlesbaren Endes (`role_end` ist dann
    /// `unknown`). `assistant_access` ist `null`, solange der Stand unbekannt ist.
    pub(crate) fn json(&self) -> serde_json::Value {
        let devices: Vec<_> = self
            .records
            .iter()
            .zip(&self.role_ends)
            .map(|(r, role_end)| {
                let accesses: Option<Vec<_>> = self.accesses_of(&r.device).map(|rows| {
                    rows.map(|access| {
                        json!({
                            "instance": access.instance,
                            "name": access.name,
                            "end": access.end.json(),
                            "current": access.current,
                        })
                    })
                    .collect()
                });
                json!({
                    "device": r.device.as_str(),
                    "node_id": r.node_id.as_str(),
                    "tenant": r.tenant.as_str(),
                    "tier": tier_name(r.tier),
                    "status": status_name(r),
                    "label": r.label,
                    "approve_optin": r.approve_optin,
                    "fingerprint": self.short_fingerprint(r.node_id.as_str()),
                    "cloud_files_fingerprint": self.fingerprints.get(r.node_id.as_str()),
                    "ended": self.is_ended(r),
                    "role_end": role_end.json(),
                    "assistant_access": accesses,
                    "assistant_access_complete": self.accesses_complete,
                })
            })
            .collect();
        let rejected: Vec<_> = self
            .rejected
            .iter()
            .map(|l| json!({ "line": l.line, "text": l.text }))
            .collect();
        json!({ "registry": self.path, "devices": devices, "rejected_lines": rejected })
    }
}

fn status_name(record: &DeviceRecord) -> &'static str {
    if record.revoked { "revoked" } else { "active" }
}

/// Ergebnis von `harw device set-tier`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SetTierOutcome {
    device: String,
    before: PermissionTier,
    after: PermissionTier,
    written: bool,
    /// Das gespeicherte Ende der Rolle; der neue Tier ändert es nicht.
    role_end: Until,
}

/// Setzt den Tier von `device`.
///
/// Ein Erhöhen auf `owner` verlangt `yes_owner`; ohne das Flag wird nichts
/// geschrieben. Unbekanntes, mehrdeutiges oder widerrufenes Gerät ist ein
/// Fehler, ebenfalls ohne Schreiben.
///
/// # Errors
/// Ein deutscher Fehlertext (siehe oben) oder ein E/A-Fehler.
pub(crate) fn set_tier(
    remote_dir: &Path,
    device: &str,
    tier: PermissionTier,
    yes_owner: bool,
) -> Result<SetTierOutcome, String> {
    let id = parse_device(device)?;
    let registry = DeviceRegistry::new(remote_dir);
    let path = registry.path().display().to_string();
    if tier == PermissionTier::Owner && !yes_owner {
        let scan = registry
            .scan()
            .map_err(|error| format!("Geräte-Registry nicht lesbar: {error}"))?;
        let mut hits = scan.records.iter().filter(|r| r.device == id);
        if let (Some(current), None) = (hits.next(), hits.next())
            && current.tier != PermissionTier::Owner
        {
            return Err(format!(
                "Das Erhöhen von Gerät '{}' ({} -> owner) verlangt --yes-owner; nichts geschrieben.",
                clean(id.as_str()),
                tier_name(current.tier)
            ));
        }
    }
    let change = registry.set_tier(&id, tier).map_err(|error| match error {
        TierChangeError::UnknownDevice => format!(
            "Gerät '{}' ist in {path} nicht eingetragen; nichts geschrieben.",
            clean(id.as_str())
        ),
        TierChangeError::Ambiguous { count } => format!(
            "{count} Einträge in {path} passen auf Gerät '{}' (mehrdeutig); nichts geschrieben. Die Datei muss bereinigt werden.",
            clean(id.as_str())
        ),
        TierChangeError::Revoked => format!(
            "Gerät '{}' ist widerrufen; sein Tier wird nicht geändert.",
            clean(id.as_str())
        ),
        TierChangeError::OwnerRole => format!(
            "Gerät '{}' hat eine Owner-Rolle; sie hat kein Ende und wird hier nicht geändert.",
            clean(id.as_str())
        ),
        TierChangeError::Io(detail) => format!("Geräte-Registry nicht schreibbar: {detail}"),
    })?;
    Ok(SetTierOutcome {
        device: id.as_str().to_owned(),
        before: change.before.tier,
        after: change.after.tier,
        written: change.written,
        role_end: Until::of_role(&registry, &change.after),
    })
}

impl SetTierOutcome {
    pub(crate) fn text(&self) -> String {
        let device = clean(&self.device);
        let mut text = if self.written {
            format!(
                "Gerät '{device}': Tier {} -> {}.\nHinweis: wirkt beim nächsten Handshake des Geräts; eine bestehende Verbindung behält ihren bisherigen Tier bis dahin.",
                tier_name(self.before),
                tier_name(self.after)
            )
        } else {
            format!(
                "Gerät '{device}' hat den Tier {} bereits; nichts geändert.",
                tier_name(self.after)
            )
        };
        match self.role_end {
            Until::Revoked => {}
            Until::At(_) if self.role_end.past() => text.push_str(&format!(
                "\nDie Rolle ist bereits beendet: {}. Dieser Befehl gibt dem Gerät keinen Zugang.",
                self.role_end.text()
            )),
            Until::At(_) => text.push_str(&format!(
                "\nDas gespeicherte Ende der Rolle bleibt in Kraft: {}.",
                self.role_end.text()
            )),
            Until::Unknown => {
                text.push_str("\nDas gespeicherte Ende der Rolle ist nicht lesbar.");
            }
        }
        text
    }

    pub(crate) fn json(&self) -> serde_json::Value {
        json!({
            "device": self.device,
            "before": tier_name(self.before),
            "after": tier_name(self.after),
            "written": self.written,
            "role_end": self.role_end.json(),
        })
    }
}

/// Ergebnis von `harw device revoke`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RevokeOutcome {
    device: String,
    changed: usize,
}

/// Widerruft `device` (idempotent: ein bereits widerrufenes Gerät ist `Ok`
/// mit `changed == 0`).
///
/// # Errors
/// Unbekanntes Gerät (kein Eintrag) oder ein E/A-Fehler.
pub(crate) fn revoke(remote_dir: &Path, device: &str) -> Result<RevokeOutcome, String> {
    let id = parse_device(device)?;
    let registry = DeviceRegistry::new(remote_dir);
    let scan = registry
        .scan()
        .map_err(|error| format!("Geräte-Registry nicht lesbar: {error}"))?;
    if !scan.records.iter().any(|r| r.device == id) {
        return Err(format!(
            "Gerät '{}' ist in {} nicht eingetragen; nichts geändert.",
            clean(id.as_str()),
            registry.path().display()
        ));
    }
    let changed = registry
        .mark_revoked(&id)
        .map_err(|error| format!("Geräte-Registry nicht schreibbar: {error}"))?;
    Ok(RevokeOutcome {
        device: id.as_str().to_owned(),
        changed,
    })
}

impl RevokeOutcome {
    pub(crate) fn text(&self) -> String {
        let device = clean(&self.device);
        let head = if self.changed == 0 {
            format!("Gerät '{device}' war bereits widerrufen; nichts zu tun.")
        } else {
            format!(
                "Gerät '{device}' widerrufen (geänderte Einträge: {}).",
                self.changed
            )
        };
        format!(
            "{head}\nHinweis: neue Handshakes werden sofort abgelehnt (die Registry wird bei jedem Handshake gelesen); ein laufendes Gateway kappt bestehende Verbindungen beim nächsten Registry-Scan (Standard: alle 5 s)."
        )
    }

    pub(crate) fn json(&self) -> serde_json::Value {
        json!({ "device": self.device, "changed": self.changed })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    const FILE: &str = "# devices of this host\n\
        node-a|dev-1|acme|observer|active|phone\n\
        \n\
        this line is broken\n\
        node-b|dev-2|acme|operator|active|laptop|approve\n\
        # end\n";

    /// Temp-Home mit Registry im echten Zustandsverzeichnis des Profils.
    fn fixture(text: &str) -> TestResult<(tempfile::TempDir, std::path::PathBuf)> {
        let home = tempfile::tempdir().map_err(ctx("temp home"))?;
        let dir = crate::session_serve_remote::remote_state_dir(home.path())
            .map_err(TestError::Unexpected)?;
        std::fs::create_dir_all(&dir).map_err(ctx("remote dir"))?;
        std::fs::write(dir.join("node-devices.conf"), text).map_err(ctx("write registry"))?;
        Ok((home, dir))
    }

    fn read(dir: &Path) -> TestResult<String> {
        std::fs::read_to_string(dir.join("node-devices.conf")).map_err(ctx("read registry"))
    }

    #[test]
    fn state_dir_is_the_gateways_remote_directory() -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("temp home"))?;
        let dir = crate::session_serve_remote::remote_state_dir(home.path())
            .map_err(TestError::Unexpected)?;
        let relative = dir.strip_prefix(home.path()).map_err(ctx("under home"))?;
        let parts: Vec<_> = relative.iter().map(|p| p.to_string_lossy()).collect();
        assert_eq!(parts.first().map(AsRef::as_ref), Some("profiles"));
        assert_eq!(
            parts
                .iter()
                .rev()
                .take(2)
                .map(AsRef::as_ref)
                .collect::<Vec<&str>>(),
            vec!["remote", "session-host"]
        );
        Ok(())
    }

    #[test]
    fn list_of_a_missing_registry_is_empty() -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("temp home"))?;
        let dir = crate::session_serve_remote::remote_state_dir(home.path())
            .map_err(TestError::Unexpected)?;
        let report = list(&dir).map_err(TestError::Unexpected)?;
        assert!(report.text().starts_with("Keine Geräte enrollt"));
        assert!(report.warnings().is_empty());
        assert_eq!(report.json()["devices"], json!([]));
        Ok(())
    }

    #[test]
    fn list_shows_rows_and_warns_about_the_broken_line() -> TestResult {
        let (_home, dir) = fixture(FILE)?;
        let report = list(&dir).map_err(TestError::Unexpected)?;
        let text = report.text();
        for needle in ["DEVICE", "NODE_ID", "TENANT", "TIER", "STATUS", "LABEL"] {
            assert!(text.contains(needle), "{text}");
        }
        assert!(text.contains("dev-1") && text.contains("observer") && text.contains("phone"));
        assert!(text.contains("dev-2") && text.contains("operator") && text.contains("laptop"));
        let warnings = report.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("Zeile 4"), "{}", warnings[0]);
        assert!(warnings[0].contains("this line is broken"));
        let json = report.json();
        assert_eq!(json["devices"].as_array().map(Vec::len), Some(2));
        assert_eq!(json["devices"][1]["approve_optin"], json!(true));
        assert_eq!(json["rejected_lines"][0]["line"], json!(4));
        Ok(())
    }

    #[test]
    fn list_shows_a_key_fingerprint_when_the_peer_is_pinned() -> TestResult {
        let (_home, dir) = fixture(FILE)?;
        let key = "ab".repeat(1952);
        std::fs::write(
            dir.join("node-peers.conf"),
            format!("node-a|{key}\nnode-b|zz\n"),
        )
        .map_err(ctx("peers"))?;
        let report = list(&dir).map_err(TestError::Unexpected)?;
        let expected = {
            let bytes = vec![0xab_u8; 1952];
            let hash = blake3::hash(&bytes);
            let hex: String = hash.as_bytes()[..8]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            format!("blake3:{hex}")
        };
        let json = report.json();
        assert_eq!(json["devices"][0]["fingerprint"], json!(expected));
        assert_eq!(
            json["devices"][0]["cloud_files_fingerprint"],
            json!(blake3::hash(&[0xab; 1952]).to_hex().to_string())
        );
        // node-b has an invalid key: no fingerprint, no error.
        assert_eq!(json["devices"][1]["fingerprint"], json!(null));
        let text = report.text();
        assert!(
            text.contains("FINGERPRINT") && text.contains(&expected),
            "{text}"
        );
        // No peers file at all is fine.
        std::fs::remove_file(dir.join("node-peers.conf")).map_err(ctx("rm"))?;
        let none = list(&dir).map_err(TestError::Unexpected)?;
        assert_eq!(none.json()["devices"][0]["fingerprint"], json!(null));
        Ok(())
    }

    #[test]
    fn list_neutralises_control_characters() -> TestResult {
        let (_home, dir) = fixture("n|d|t|observer|active|\u{1b}[31mred\n\u{1b}[2J bad\n")?;
        let report = list(&dir).map_err(TestError::Unexpected)?;
        assert!(!report.text().contains('\u{1b}'));
        assert!(report.warnings().iter().all(|w| !w.contains('\u{1b}')));
        Ok(())
    }

    #[test]
    fn set_tier_changes_only_the_target_line_and_keeps_comments() -> TestResult {
        let (_home, dir) = fixture(FILE)?;
        let outcome = set_tier(&dir, "dev-1", PermissionTier::Operator, false)
            .map_err(TestError::Unexpected)?;
        assert_eq!(outcome.before, PermissionTier::Observer);
        assert_eq!(outcome.after, PermissionTier::Operator);
        assert!(outcome.text().contains("observer -> operator"));
        assert_eq!(
            read(&dir)?,
            FILE.replace(
                "node-a|dev-1|acme|observer|active|phone",
                "node-a|dev-1|acme|operator|active|phone"
            )
        );
        Ok(())
    }

    #[test]
    fn owner_without_yes_owner_is_refused_and_writes_nothing() -> TestResult {
        let (_home, dir) = fixture(FILE)?;
        let result = set_tier(&dir, "dev-1", PermissionTier::Owner, false);
        let error = result.err().ok_or(TestError::Missing("an error"))?;
        assert!(error.contains("--yes-owner"), "{error}");
        assert_eq!(read(&dir)?, FILE);
        Ok(())
    }

    #[test]
    fn owner_with_yes_owner_is_written_and_reread_by_the_parser() -> TestResult {
        let (_home, dir) = fixture(FILE)?;
        set_tier(&dir, "dev-1", PermissionTier::Owner, true).map_err(TestError::Unexpected)?;
        // Round trip through the existing parser (`records`), not our own view.
        let records = DeviceRegistry::new(&dir)
            .records()
            .map_err(ctx("records"))?;
        let dev1 = records
            .iter()
            .find(|r| r.device.as_str() == "dev-1")
            .ok_or(TestError::Missing("dev-1"))?;
        assert_eq!(dev1.tier, PermissionTier::Owner);
        assert_eq!(records.len(), 2);
        // Already owner: no flag needed, nothing to write.
        let again =
            set_tier(&dir, "dev-1", PermissionTier::Owner, false).map_err(TestError::Unexpected)?;
        assert!(!again.written);
        Ok(())
    }

    #[test]
    fn lowering_from_owner_needs_no_flag() -> TestResult {
        let (_home, dir) = fixture("n|d|t|owner|active|x\n")?;
        set_tier(&dir, "d", PermissionTier::Observer, false).map_err(TestError::Unexpected)?;
        assert_eq!(read(&dir)?, "n|d|t|observer|active|x\n");
        Ok(())
    }

    #[test]
    fn unknown_ambiguous_and_invalid_device_write_nothing() -> TestResult {
        let text = "n1|dup|t|observer|active|a\nn2|dup|t|observer|active|b\n";
        let (_home, dir) = fixture(text)?;
        for (device, needle) in [
            ("nope", "nicht eingetragen"),
            ("dup", "mehrdeutig"),
            ("", "Ungültige Geräte-ID"),
        ] {
            let error = set_tier(&dir, device, PermissionTier::Operator, false)
                .err()
                .ok_or(TestError::Missing("an error"))?;
            assert!(error.contains(needle), "{device}: {error}");
        }
        // Even with --yes-owner an ambiguous device stays untouched.
        assert!(set_tier(&dir, "dup", PermissionTier::Owner, true).is_err());
        assert_eq!(read(&dir)?, text);
        Ok(())
    }

    #[test]
    fn revoke_is_idempotent_and_takes_effect_for_record_for() -> TestResult {
        let (_home, dir) = fixture(FILE)?;
        let first = revoke(&dir, "dev-2").map_err(TestError::Unexpected)?;
        assert_eq!(first.changed, 1);
        assert!(first.text().contains("nächsten Handshake") || first.text().contains("Handshakes"));
        let second = revoke(&dir, "dev-2").map_err(TestError::Unexpected)?;
        assert_eq!(second.changed, 0);
        assert!(second.text().contains("bereits widerrufen"));
        let node = harw_types::NodeId::try_from_str("node-b").map_err(ctx("node id"))?;
        let record = DeviceRegistry::new(&dir)
            .record_for(&node)
            .map_err(ctx("record_for"))?
            .ok_or(TestError::Missing("record"))?;
        assert!(record.revoked);
        assert!(revoke(&dir, "nope").is_err());
        Ok(())
    }

    #[test]
    fn tier_changes_on_a_revoked_device_are_refused() -> TestResult {
        let (_home, dir) = fixture(FILE)?;
        revoke(&dir, "dev-1").map_err(TestError::Unexpected)?;
        let before = read(&dir)?;
        let error = set_tier(&dir, "dev-1", PermissionTier::Operator, false)
            .err()
            .ok_or(TestError::Missing("an error"))?;
        assert!(error.contains("widerrufen"), "{error}");
        assert_eq!(read(&dir)?, before);
        Ok(())
    }

    #[test]
    fn list_names_the_end_of_each_role_and_never_invents_an_access() -> TestResult {
        let (home, dir) = fixture(
            "n1|ended|t|operator|active|a\nn2|timed|t|operator|active|b\n\
             n3|open|t|operator|active|c\nn4|boss|t|owner|active|d\n",
        )?;
        let registry = DeviceRegistry::new(&dir);
        for (device, end) in [("ended", 1), ("timed", 4_000_000_000)] {
            let device = DeviceId::try_from_str(device).map_err(ctx("device"))?;
            registry
                .set_role_end(&device, Some(end))
                .map_err(|_| TestError::Missing("role end"))?;
        }
        let report = list(&dir).map_err(TestError::Unexpected)?;
        let text = report.text();
        for needle in [
            "ROLLE BIS",
            "ZUGANG BIS",
            "beendet",
            "bis zum Widerruf",
            "unbekannt",
        ] {
            assert!(text.contains(needle), "{needle}: {text}");
        }
        let json = report.json();
        let device = |name: &str| {
            json["devices"]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row["device"] == json!(name)))
                .cloned()
                .ok_or(TestError::Missing("device"))
        };
        for (name, ended, end) in [
            (
                "ended",
                true,
                json!({ "state": "at", "at": "1970-01-01T00:00:01Z" }),
            ),
            (
                "timed",
                false,
                json!({ "state": "at", "at": "2096-10-02T07:06:40Z" }),
            ),
            (
                "open",
                false,
                json!({ "state": "until_revoked", "at": null }),
            ),
            (
                "boss",
                false,
                json!({ "state": "until_revoked", "at": null }),
            ),
        ] {
            let row = device(name)?;
            // The present values stay as they were.
            assert_eq!(row["status"], json!("active"), "{name}");
            assert_eq!(row["ended"], json!(ended), "{name}");
            assert_eq!(row["role_end"], end, "{name}");
            // Not read, so unknown and not empty.
            assert_eq!(row["assistant_access"], json!(null));
            assert_eq!(row["assistant_access_complete"], json!(false));
            for key in [
                "device",
                "node_id",
                "tenant",
                "tier",
                "label",
                "approve_optin",
                "fingerprint",
                "cloud_files_fingerprint",
            ] {
                assert!(row.get(key).is_some(), "{key}");
            }
        }
        // Without a usable server configuration the list still works.
        #[cfg(all(target_os = "linux", feature = "onion"))]
        {
            let report = report.with_accesses(home.path());
            assert_eq!(report.json()["devices"][0]["assistant_access"], json!(null));
        }
        drop(home);
        Ok(())
    }

    #[test]
    fn known_accesses_are_listed_and_an_incomplete_read_says_so() -> TestResult {
        let (_home, dir) = fixture("n1|a|t|operator|active|x\nn2|b|t|operator|active|y\n")?;
        let mut report = list(&dir).map_err(TestError::Unexpected)?;
        report.accesses = Some(vec![AssistantEnd {
            device: "a".to_owned(),
            instance: "one".to_owned(),
            name: "\u{1b}Helper".to_owned(),
            end: Until::Revoked,
            current: false,
        }]);
        report.accesses_complete = true;
        let id = |name| DeviceId::try_from_str(name).map_err(ctx("device"));
        assert_eq!(
            report.access_text(&id("a")?),
            "?Helper: bis zum Widerruf (ruht)"
        );
        assert_eq!(report.access_text(&id("b")?), "-");
        assert_eq!(
            report.json()["devices"][0]["assistant_access"][0]["current"],
            json!(false)
        );
        report.accesses_complete = false;
        assert_eq!(report.access_text(&id("b")?), "unvollständig");
        Ok(())
    }

    #[test]
    fn an_ended_device_needs_yes_owner_and_a_lower_tier_keeps_the_end() -> TestResult {
        let (_home, dir) = fixture("n|d|t|operator|active|x\n")?;
        let device = DeviceId::try_from_str("d").map_err(ctx("device"))?;
        DeviceRegistry::new(&dir)
            .set_role_end(&device, Some(1))
            .map_err(|_| TestError::Missing("role end"))?;
        let error = set_tier(&dir, "d", PermissionTier::Owner, false)
            .err()
            .ok_or(TestError::Missing("an error"))?;
        assert!(error.contains("--yes-owner"), "{error}");
        assert_eq!(read(&dir)?, "n|d|t|operator|active|x\n");
        let lower =
            set_tier(&dir, "d", PermissionTier::Observer, false).map_err(TestError::Unexpected)?;
        assert!(lower.text().contains("bereits beendet"), "{}", lower.text());
        assert_eq!(lower.json()["role_end"]["state"], json!("at"));
        // The present fields stay.
        assert_eq!(lower.json()["before"], json!("operator"));
        assert_eq!(lower.json()["after"], json!("observer"));
        assert_eq!(lower.json()["written"], json!(true));
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn the_request_commands_accept_no_shortcut_to_an_approval() -> TestResult {
        use clap::Parser as _;

        let parse = |args: &[&str]| {
            crate::cli::Cli::try_parse_from(["harw", "device"].iter().chain(args)).map(|cli| {
                match cli.command {
                    Some(crate::cli::Command::Device { action }) => Some(action),
                    _ => None,
                }
            })
        };
        let parsed = |args: &[&str]| {
            parse(args)
                .map_err(ctx("arguments"))?
                .ok_or(TestError::Missing("device action"))
        };
        assert!(matches!(parsed(&["requests"])?, DeviceAction::Requests));
        assert!(matches!(
            parsed(&["approve"])?,
            DeviceAction::Approve {
                id: None,
                duration: None,
                until_revoked: false,
                confirm: None
            }
        ));
        assert!(matches!(
            parsed(&["approve", "x", "--for", "30d", "--confirm", "d"])?,
            DeviceAction::Approve {
                id: Some(_),
                duration: Some(2_592_000),
                until_revoked: false,
                confirm: Some(_)
            }
        ));
        assert!(matches!(
            parsed(&["refuse", "x"])?,
            DeviceAction::Refuse { .. }
        ));
        assert!(matches!(
            parsed(&["add", "--file", "phone.json"])?,
            DeviceAction::Add { file: Some(_) }
        ));
        for refused in [
            &["approve", "--for", "30d"][..],
            &["approve", "--until-revoked"],
            &["approve", "--confirm", "d"],
            &["approve", "x", "--for", "30d", "--until-revoked"],
            &["approve", "x", "--for", "30"],
            &["approve", "x", "--for", "+1d"],
            &["approve", "x", "--for", "0h"],
            &["approve", "x", "--for", "367d"],
            // The owner role has no option.
            &["approve", "x", "--owner"],
            &["add", "--owner"],
            &["add", "--yes-owner"],
            &["refuse"],
        ] {
            assert!(parse(refused).is_err(), "{refused:?}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn written_files_are_mode_0600() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;
        let (_home, dir) = fixture(FILE)?;
        let path = dir.join("node-devices.conf");
        let mode = |p: &Path| -> TestResult<u32> {
            Ok(std::fs::metadata(p)
                .map_err(ctx("metadata"))?
                .permissions()
                .mode()
                & 0o777)
        };
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .map_err(ctx("chmod"))?;
        set_tier(&dir, "dev-1", PermissionTier::Operator, false).map_err(TestError::Unexpected)?;
        assert_eq!(mode(&path)?, 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .map_err(ctx("chmod"))?;
        revoke(&dir, "dev-2").map_err(TestError::Unexpected)?;
        assert_eq!(mode(&path)?, 0o600);
        Ok(())
    }

    #[test]
    fn run_works_against_a_temp_home() -> TestResult {
        let (home, _dir) = fixture(FILE)?;
        let global = GlobalArgs {
            home: Some(home.path().to_path_buf()),
            ..GlobalArgs::default()
        };
        run(&global, DeviceAction::List).map_err(TestError::Unexpected)?;
        let error = run(
            &global,
            DeviceAction::SetTier {
                device: "dev-1".to_owned(),
                tier: DeviceTier::Owner,
                yes_owner: false,
            },
        )
        .err()
        .ok_or(TestError::Missing("an error"))?;
        assert!(error.contains("--yes-owner"));
        Ok(())
    }
}
