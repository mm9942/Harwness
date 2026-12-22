//! Kostenbewusste Auflösung: welcher Prozess besitzt einen Listener-Socket, und zu welcher cgroup gehört er.
//!
//! # Verantwortungsbereich
//! Löst eine Menge gesuchter Socket-Inodes (aus [`crate::procnet`]) auf
//! besitzende Prozess-IDs auf ([`resolve_owners`]) und liest — nur für
//! tatsächlich gefundene Prozesse — deren reale UID und cgroup
//! ([`read_actor`]). Der Sensor nutzt darunter `scan_owners` und
//! `read_owner`: zusätzlich mit Prozessname, geprüfter Startzeit und der
//! Unterscheidung „verweigert" / „nicht gefunden". Kennt keine
//! Verbindungsziele und keine Portnummern; das bleibt Sache von
//! [`crate::procnet`] und [`crate::sensor`].
//!
//! # Kostenmodell (der teure Teil dieses Sensors)
//! Die Umkehrung "Inode → Prozess" existiert im Kernel nicht direkt; der
//! einzige Weg dorthin ist, `/proc/<pid>/fd/*` je Prozess aufzulisten und die
//! Symlink-Ziele (`socket:[<inode>]`) mit den gesuchten Inodes abzugleichen.
//! Im ungünstigen Fall bedeutet das: alle PIDs mal alle Deskriptoren. Zwei
//! Entscheidungen halten das im Rahmen:
//!
//! 1. **Eine Sammlung, ein Durchlauf.** [`resolve_owners`] bekommt die
//!    *vollständige* Menge gesuchter Inodes auf einmal (siehe
//!    [`crate::sensor::ListenerSensor::poll`]) und durchläuft `/proc`
//!    genau einmal — nicht einmal je Socket. Ein Sensor mit N offenen
//!    Listenern kostet also einen Prozess-Durchlauf, nicht N.
//! 2. **Früher Abbruch.** Sobald jede gesuchte Inode einem Prozess
//!    zugeordnet ist, bricht [`resolve_owners`] sowohl die
//!    Deskriptor-Schleife des aktuellen Prozesses als auch die
//!    PID-Schleife selbst ab — ein Host mit tausend Prozessen, aber nur
//!    drei offenen Listenern, deren Besitzer früh in der PID-Liste
//!    auftauchen, durchsucht in der Praxis nur einen Bruchteil von `/proc`.
//!
//! Trotzdem bleibt das der teuerste Teil dieses Sensors. Ein Sentinel, der
//! ihn bei jedem Abruf erneut in voller Tiefe laufen lässt, ohne die
//! Poll-Frequenz dieses Sensors bewusst niedrig zu halten, riskiert genau
//! das Schicksal, vor dem die Aufgabenstellung warnt: ein Sensor, der eine
//! Sekunde braucht, wird abgeschaltet — und meldet danach gar nichts mehr.
//!
//! UID und cgroup werden **nicht** im selben Durchlauf mitgesammelt, sondern
//! erst danach, gezielt für die (typischerweise wenigen) tatsächlich
//! gefundenen Besitzer-PIDs gelesen ([`read_actor`]) — auch das hält die
//! Zusatzkosten proportional zur Zahl der Listener, nicht zur Zahl der
//! Prozesse.
//!
//! # Bewusste Ausnahme von „kein direkter `std::fs`-Zugriff"
//! `harw_dod_readfs` bietet weder ein Auflisten von Verzeichnisinhalten noch
//! ein Lesen eines Symlink-*Ziels* an (nur [`harw_dod_cap::ReadScope::open`],
//! das eine Datei nach Symlink-Auflösung öffnet — für ein `/proc/<pid>/fd`-
//! Element wie `socket:[12345]` schlägt das fehl, weil dieses Ziel keine
//! reale Datei ist, die sich öffnen ließe). [`resolve_owners`] ruft deshalb,
//! wie schon `harw_dod_readfs::glob` es für die Verzeichnisauflistung tut
//! (siehe dessen Moduldokumentation), ausdrücklich `std::fs::read_dir` und
//! zusätzlich `std::fs::read_link` auf — Letzteres hat in `harw-dod-readfs`
//! noch **keine** Entsprechung (siehe Crate-Dokumentation, Abschnitt
//! "Lücke"). Jeder so konstruierte Pfad wird vor dem Zugriff über
//! [`harw_dod_cap::ReadScope::allows`] geprüft (eine reine, kanonisierungsfreie
//! Prüfung — `std::fs::canonicalize` liefe für einen Socket-Symlink ohnehin
//! ins Leere, siehe oben); er kann strukturell nie außerhalb liegen, da er
//! stets als `root.join(..)` unterhalb eines bereits geprüften `root`
//! entsteht, aber die Prüfung bleibt als Verteidigung in der Tiefe erhalten.
//!
//! # Prozesse, die nicht gelesen werden können
//! Ein `/proc/<pid>/fd`, das nicht gelistet werden kann (fremder Benutzer,
//! oder der Prozess ist zwischen dem Lesen von `/proc/net/*` und diesem
//! Durchlauf beendet worden), wird **übersprungen** — das ist die
//! Voreinstellung eines unprivilegierten Sensors, kein Fehler dieses
//! Abrufs. Ebenso ist eine nicht auflösbare UID oder cgroup kein Fehler:
//! [`read_actor`] liefert dafür `None`.
//!
//! Der Durchlauf merkt sich aber, ob dabei ein Zugriff **verweigert** wurde
//! (`EACCES`/`EPERM`). Ein Socket ohne gefundenen Prozess gilt dann als
//! [`ListenerOwner::NoPermission`], sonst als [`ListenerOwner::NotFound`]. Es
//! werden dafür keine zusätzlichen Rechte verlangt.
//!
//! # Wiederverwendete Prozess-IDs
//! Zwischen Durchlauf und Lesen kann ein Prozess enden und seine PID neu
//! vergeben werden. Der Durchlauf hält deshalb je Treffer die Startzeit fest
//! und prüft danach, ob der Deskriptor noch denselben Socket nennt;
//! `read_owner` liest die Startzeit am Ende erneut. Weicht sie ab oder ist
//! sie nicht lesbar, gilt der Besitzer als nicht gefunden. Die Mehrkosten
//! fallen nur je Treffer an, nicht je Prozess.
//!
//! # Prozessname
//! Ein Prozess setzt seinen Namen selbst. Er wird begrenzt gelesen und
//! escapt: alles außer druckbarem ASCII und Leerzeichen erscheint als
//! `\u{…}`.
//!
//! # Nebenläufigkeit
//! Zustandslose freie Funktionen; `Send + Sync`. Sie führen
//! Betriebssystem-I/O aus (`read_dir`, `read_link`, Dateilesungen über
//! `harw_dod_readfs` und [`harw_dod_cap::ReadScope::open`]), halten aber
//! keinen Zustand über den Aufruf hinaus.
//!
//! # Fehler
//! Keine eigenen — alle Funktionen sind total: ein nicht auflösbarer
//! Prozess, eine nicht lesbare cgroup-Datei oder eine fehlende UID-Zeile
//! führen zu `None`/einem leeren Ergebnis, nie zu einem `Result::Err`. Das
//! ist eine bewusste Entscheidung: nur das Lesen der vier Listener-Tabellen
//! selbst ([`crate::procnet::collect_listeners`]) kann diesen Sensor-Abruf
//! insgesamt scheitern lassen.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use harw_dod_cap::ReadScope;
use harw_dod_signals::{Actor, ListenerOwner, ProcessContext};
use harw_types::CgroupId;

/// Obergrenze je gelesener Datei unter `/proc/<pid>` (`stat`, `status`,
/// `comm`); die ausgewerteten Felder stehen weit davor.
const MAX_PROCESS_FILE_BYTES: u64 = 4096;

/// Ein Prozess, der beim Durchlauf einen gesuchten Socket offen hatte.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Candidate {
    /// Die Prozess-ID.
    pub(crate) pid: u32,
    /// Startzeit in Ticks seit dem Booten; `None`, wenn sie nicht lesbar war
    /// oder der Deskriptor danach nicht mehr denselben Socket nannte.
    pub(crate) start: Option<u64>,
}

/// Ergebnis eines Durchlaufs über `/proc/<pid>/fd/*`.
#[derive(Debug, Default)]
pub(crate) struct OwnerScan {
    /// Je gefundener Inode der erste besitzende Prozess.
    pub(crate) candidates: HashMap<u64, Candidate>,
    /// Ob mindestens ein Zugriff mangels Berechtigung verweigert wurde.
    pub(crate) refused: bool,
}

impl OwnerScan {
    /// Der Akteur hinter `inode` und wie sicher er bestimmt ist.
    ///
    /// Der Akteur ist genau bei [`ListenerOwner::Resolved`] gesetzt.
    pub(crate) fn owner_of(
        &self,
        scope: &ReadScope,
        root: &Path,
        inode: u64,
    ) -> (Option<Actor>, ListenerOwner) {
        match self.candidates.get(&inode) {
            Some(candidate) => match read_owner(scope, root, *candidate) {
                Some(actor) => (Some(actor), ListenerOwner::Resolved),
                None => (None, ListenerOwner::NotFound),
            },
            None if self.refused => (None, ListenerOwner::NoPermission),
            None => (None, ListenerOwner::NotFound),
        }
    }
}

/// Findet für jede gesuchte Inode-Nummer die besitzende Prozess-ID, in genau
/// einem Durchlauf über `/proc/<pid>/fd/*`.
///
/// # Description
/// Siehe Moduldokumentation für das vollständige Kostenmodell. Listet
/// `root` (die numerischen Einträge darin sind PIDs), dann je PID
/// `root/<pid>/fd`; jeder Eintrag darin ist ein Symlink, dessen Ziel bei
/// einem Socket-Deskriptor die Form `socket:[<inode>]` hat
/// ([`parse_socket_inode`]). Bricht früh ab, sobald jede gesuchte Inode
/// einer PID zugeordnet ist.
///
/// # Arguments
/// - `scope` (`&ReadScope`): der Lesebereich; `root` und jeder besuchte
///   Unterpfad werden dagegen geprüft.
/// - `root` (`&Path`): die `/proc`-Wurzel (oder ihr Fixture-Äquivalent).
/// - `inodes` (`&HashSet<u64>`): die gesuchten Socket-Inodes, typischerweise
///   die Inodes aller in einem Abruf gefundenen [`crate::procnet::ListenerRecord`]s.
///
/// # Returns
/// Eine Abbildung von Inode auf besitzende PID, für jede gefundene Inode.
/// Eine gesuchte Inode, deren Prozess nicht auflösbar war (fremder Benutzer,
/// bereits beendet, oder auf diesem Host gar nicht mehr vorhanden), fehlt im
/// Ergebnis — das ist kein Fehler dieser Funktion.
///
/// # Concurrency
/// Zustandslos; von jedem Thread parallel aufrufbar (jeder Aufruf öffnet und
/// schließt seine eigenen Verzeichnis-Handles).
///
/// # Examples
/// ```rust,no_run
/// use std::collections::HashSet;
/// use std::path::Path;
/// use harw_dod_cap::ReadScope;
/// use harw_dod_listener::owner::resolve_owners;
///
/// let scope = ReadScope::from_roots([Path::new("/proc").to_path_buf()]);
/// let inodes: HashSet<u64> = [12345].into_iter().collect();
/// let owners = resolve_owners(&scope, Path::new("/proc"), &inodes);
/// assert!(owners.get(&12345).is_none() || owners.len() <= 1);
/// ```
pub fn resolve_owners(scope: &ReadScope, root: &Path, inodes: &HashSet<u64>) -> HashMap<u64, u32> {
    scan_owners(scope, root, inodes)
        .candidates
        .into_iter()
        .map(|(inode, candidate)| (inode, candidate.pid))
        .collect()
}

/// Der Durchlauf hinter [`resolve_owners`], mit Startzeit je Treffer und der
/// Angabe, ob ein Zugriff verweigert wurde (siehe Moduldokumentation).
pub(crate) fn scan_owners(scope: &ReadScope, root: &Path, inodes: &HashSet<u64>) -> OwnerScan {
    let mut remaining: HashSet<u64> = inodes.clone();
    let mut scan = OwnerScan::default();

    if remaining.is_empty() || !scope.allows(root) {
        return scan;
    }

    let pid_entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            scan.refused = is_refusal(&error);
            return scan;
        }
    };

    for pid_entry in pid_entries.flatten() {
        if remaining.is_empty() {
            break;
        }

        let Some(pid) = pid_entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            // Nicht-numerischer Eintrag unter `/proc` (z. B. "self", "net",
            // "sys") — keine PID, nichts zu tun.
            continue;
        };

        let fd_dir = root.join(pid.to_string()).join("fd");
        if !scope.allows(&fd_dir) {
            continue;
        }

        // Unlesbar (fremder Benutzer) oder der Prozess ist zwischen dem
        // Lesen der Listener-Tabellen und diesem Durchlauf beendet worden —
        // beides führt zum selben, harmlosen "diesen Prozess überspringen";
        // nur eine Verweigerung wird gemerkt.
        let fd_entries = match std::fs::read_dir(&fd_dir) {
            Ok(entries) => entries,
            Err(error) => {
                scan.refused |= is_refusal(&error);
                continue;
            }
        };

        for fd_entry in fd_entries.flatten() {
            if remaining.is_empty() {
                break;
            }

            let fd_path = fd_entry.path();
            if !scope.allows(&fd_path) {
                continue;
            }

            // `std::fs::read_link` liest das rohe Symlink-Ziel, ohne es
            // aufzulösen — siehe Moduldokumentation, warum
            // `ReadScope::open`/`canonicalize` hier nicht funktionieren
            // würden.
            let target = match std::fs::read_link(&fd_path) {
                Ok(target) => target,
                Err(error) => {
                    scan.refused |= is_refusal(&error);
                    continue;
                }
            };

            let Some(inode) = parse_socket_inode(&target) else {
                continue;
            };

            if remaining.remove(&inode) {
                let start = confirmed_start(scope, root, pid, &fd_path, inode);
                scan.candidates.insert(inode, Candidate { pid, start });
            }
        }
    }

    scan
}

/// Ob ein Zugriff mangels Berechtigung scheiterte — im Unterschied zu einem
/// inzwischen beendeten Prozess (`NotFound`).
fn is_refusal(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::PermissionDenied
}

/// Startzeit von `pid`, sofern `fd_path` danach noch denselben Socket nennt.
fn confirmed_start(
    scope: &ReadScope,
    root: &Path,
    pid: u32,
    fd_path: &Path,
    inode: u64,
) -> Option<u64> {
    let start = read_start_ticks(scope, root, pid)?;
    let target = std::fs::read_link(fd_path).ok()?;
    (parse_socket_inode(&target) == Some(inode)).then_some(start)
}

/// Extrahiert die Inode-Nummer aus einem `socket:[<inode>]`-Symlink-Ziel.
///
/// Andere Ziele (reguläre Dateien, Pipes `pipe:[<inode>]`, anonyme Inodes,
/// Verzeichnisse) liefern `None` — sie sind keine Sockets und für diesen
/// Sensor uninteressant.
fn parse_socket_inode(target: &Path) -> Option<u64> {
    let text = target.to_str()?;
    text.strip_prefix("socket:[")?
        .strip_suffix(']')?
        .parse::<u64>()
        .ok()
}

/// Liest UID und cgroup des Prozesses `pid`, bestmöglich.
///
/// # Description
/// Liefert `None`, wenn nicht einmal die UID auflösbar ist — ein `Actor`
/// ohne UID lässt sich nicht ehrlich bilden (`Actor::uid` ist keine
/// `Option`). Ist die UID lesbar, aber die cgroup nicht, entsteht trotzdem
/// ein `Actor`, mit `cgroup: None` (siehe [`read_cgroup`] und die
/// Crate-Dokumentation für die Unterscheidung dieser beiden Fälle).
///
/// # Arguments
/// - `scope` (`&ReadScope`): der Lesebereich.
/// - `root` (`&Path`): die `/proc`-Wurzel (oder ihr Fixture-Äquivalent).
/// - `pid` (`u32`): die aufzulösende Prozess-ID.
///
/// # Returns
/// `Some(Actor)` mit der realen UID aus `/proc/<pid>/status` und, falls
/// auflösbar, der `CgroupId` aus `/proc/<pid>/cgroup`; `auid` ist immer
/// `None` — dieser Sensor hat keinen Zugriff auf das Audit-Subsystem
/// (`Capability::ReadAuditNetlink` gehört einer anderen Sensor-Crate).
/// `process` trägt `pid` selbst (PL-100 WP0.15, `ProcessContext::from_pid`;
/// `ppid`, `comm` und `euid` bleiben `None`, diese Funktion liest sie nicht —
/// den Namen ergänzt erst der Sensor nach geprüfter Startzeit).
/// `None`, wenn nicht einmal die UID lesbar war.
///
/// # Concurrency
/// Zustandslos; von jedem Thread parallel aufrufbar.
///
/// # Examples
/// ```rust,no_run
/// use std::path::Path;
/// use harw_dod_cap::ReadScope;
/// use harw_dod_listener::owner::read_actor;
///
/// let scope = ReadScope::from_roots([Path::new("/proc").to_path_buf()]);
/// let actor = read_actor(&scope, Path::new("/proc"), 1);
/// // `init`/PID 1 ist meist lesbar; auf Hosts ohne Berechtigung liefert dies `None`.
/// let _ = actor;
/// ```
pub fn read_actor(scope: &ReadScope, root: &Path, pid: u32) -> Option<Actor> {
    let uid = read_uid(scope, root, pid)?;
    let cgroup = read_cgroup(scope, root, pid);
    Some(Actor {
        uid,
        auid: None,
        cgroup,
        process: ProcessContext::from_pid(pid),
    })
}

/// Liest die reale UID aus `/proc/<pid>/status` (die Zeile `Uid:` trägt
/// real, effektiv, gespeichert und Dateisystem-UID in dieser Reihenfolge;
/// die erste ist die reale UID).
fn read_uid(scope: &ReadScope, root: &Path, pid: u32) -> Option<u32> {
    let bytes = read_process_file(scope, root, pid, "status")?;
    // Der Prozessname in derselben Datei muss kein UTF-8 sein.
    let text = String::from_utf8_lossy(&bytes);
    let uid_line = text.lines().find(|line| line.starts_with("Uid:"))?;
    uid_line.split_whitespace().nth(1)?.parse::<u32>().ok()
}

/// Liest höchstens [`MAX_PROCESS_FILE_BYTES`] Bytes aus
/// `/proc/<pid>/<name>`. Bytes statt Text: `harw_dod_readfs` lehnt Dateien
/// mit ungültigem UTF-8 ab, und ein Prozess kann seinen Namen frei wählen.
fn read_process_file(scope: &ReadScope, root: &Path, pid: u32, name: &str) -> Option<Vec<u8>> {
    let path = root.join(pid.to_string()).join(name);
    let mut bytes = Vec::new();
    scope
        .open(&path)
        .ok()?
        .take(MAX_PROCESS_FILE_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(bytes)
}

/// Startzeit des Prozesses in Ticks seit dem Booten (Feld 22 von
/// `/proc/<pid>/stat`, siehe proc(5)).
///
/// Nur zum Vergleich innerhalb eines Abrufs; nicht
/// [`ProcessContext::start_boottime_ns`].
fn read_start_ticks(scope: &ReadScope, root: &Path, pid: u32) -> Option<u64> {
    let bytes = read_process_file(scope, root, pid, "stat")?;
    let text = String::from_utf8_lossy(&bytes);
    // Der Name in Feld 2 darf selbst `)` und Leerzeichen enthalten; erst nach
    // der letzten Klammer beginnt Feld 3.
    let (_, fields) = text.rsplit_once(')')?;
    fields.split_whitespace().nth(19)?.parse::<u64>().ok()
}

/// Liest den Akteur eines Treffers samt Prozessname, sofern während des
/// Lesens derselbe Prozess unter der PID lief.
///
/// # Returns
/// `None` ohne bestätigte Startzeit, bei abweichender Startzeit am Ende oder
/// ohne lesbare UID. Ein fehlender oder leerer Name lässt nur `comm` leer.
pub(crate) fn read_owner(scope: &ReadScope, root: &Path, candidate: Candidate) -> Option<Actor> {
    let start = candidate.start?;
    let mut actor = read_actor(scope, root, candidate.pid)?;
    let comm = read_comm(scope, root, candidate.pid);
    if read_start_ticks(scope, root, candidate.pid) != Some(start) {
        return None;
    }
    if let Some(process) = actor.process.as_mut() {
        process.comm = comm;
    }
    Some(actor)
}

/// Prozessname aus `/proc/<pid>/comm`, begrenzt und escapt.
fn read_comm(scope: &ReadScope, root: &Path, pid: u32) -> Option<String> {
    let bytes = read_process_file(scope, root, pid, "comm")?;
    let name = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let name = name
        .get(..ProcessContext::KERNEL_COMM_BYTES)
        .unwrap_or(name);
    if name.is_empty() {
        return None;
    }
    Some(escape_comm(&String::from_utf8_lossy(name)))
}

/// Ersetzt alles außer druckbarem ASCII und Leerzeichen durch `\u{XXXX}`
/// (dieselbe Form wie `harw_untrusted_text`).
///
/// Höchstens [`ProcessContext::COMM_MAX_CHARS`] Zeichen; gekürzt wird nie
/// innerhalb einer Ersatzform, und `…` steht dann am Ende.
fn escape_comm(name: &str) -> String {
    let pieces: Vec<String> = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_graphic() || ch == ' ' {
                ch.to_string()
            } else {
                format!("\\u{{{:04x}}}", u32::from(ch))
            }
        })
        .collect();
    // Alle Ersatzformen sind ASCII: Bytes und Zeichen zählen gleich.
    let total: usize = pieces.iter().map(String::len).sum();
    if total <= ProcessContext::COMM_MAX_CHARS {
        return pieces.concat();
    }
    let mut shortened = String::new();
    for piece in &pieces {
        // Ein Zeichen bleibt für die Auslassung frei.
        if shortened.len().saturating_add(piece.len()) >= ProcessContext::COMM_MAX_CHARS {
            break;
        }
        shortened.push_str(piece);
    }
    shortened.push('…');
    shortened
}

/// Liest die cgroup aus `/proc/<pid>/cgroup`, siehe [`parse_cgroup_id`] für
/// die Auswahlregel bei mehreren Zeilen.
fn read_cgroup(scope: &ReadScope, root: &Path, pid: u32) -> Option<CgroupId> {
    let path: PathBuf = root.join(pid.to_string()).join("cgroup");
    let content = harw_dod_readfs::read_to_string(scope, &path).ok()?;
    parse_cgroup_id(&content)
}

/// Parst den Inhalt von `/proc/<pid>/cgroup` zu einer [`CgroupId`].
///
/// # Description
/// Jede Zeile hat die Form `<hierarchy-id>:<controller-liste>:<pfad>`. Auf
/// einem cgroup-v2-System (dem Regelfall) gibt es genau eine Zeile mit
/// Hierarchie-ID `0` und leerer Controller-Liste (`0::/pfad`); diese hat
/// Vorrang, falls vorhanden. Sonst — reines cgroup-v1, mehrere
/// Hierarchie-Zeilen — wird der Pfad der ersten wohlgeformten, nicht-leeren
/// Zeile verwendet: ein Prozess gehört in jeder v1-Hierarchie potenziell zu
/// einer anderen cgroup, und ohne eine einzige, konsistente Auswahlregel
/// würde diese Funktion für denselben Prozess bei jedem Aufruf ein anderes
/// Ergebnis liefern können, je nachdem, welche Hierarchie gerade zuerst
/// geprüft wird.
///
/// Verwendet [`CgroupId::from_str`] — den unvalidierten Konstruktor, der den
/// übergebenen Pfad unverändert übernimmt, **nicht** [`CgroupId::new`], das
/// eine zufällige UUID erzeugen würde und mit dem gelesenen Pfad nichts zu
/// tun hätte.
///
/// # Arguments
/// - `content` (`&str`): der vollständige Inhalt von `/proc/<pid>/cgroup`.
///
/// # Returns
/// `Some(CgroupId)`, wenn mindestens eine Zeile einen nicht-leeren Pfad
/// trägt; `None` bei leerem Inhalt oder wenn jede Zeile weniger als drei
/// durch `:` getrennte Felder hat oder einen leeren Pfad trägt.
///
/// # Examples
/// ```rust
/// use harw_dod_listener::owner::parse_cgroup_id;
///
/// let v2 = "0::/user.slice/user-1000.slice/session-3.scope\n";
/// assert_eq!(
///     parse_cgroup_id(v2).map(|id| id.as_str().to_owned()),
///     Some("/user.slice/user-1000.slice/session-3.scope".to_owned())
/// );
/// assert_eq!(parse_cgroup_id(""), None);
/// ```
pub fn parse_cgroup_id(content: &str) -> Option<CgroupId> {
    let mut first_valid: Option<String> = None;

    for line in content.lines() {
        let mut fields = line.splitn(3, ':');
        let (Some(hierarchy), Some(_controllers), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };

        if path.trim().is_empty() {
            continue;
        }

        if hierarchy == "0" {
            return Some(CgroupId::from_str(path.to_owned()));
        }

        if first_valid.is_none() {
            first_valid = Some(path.to_owned());
        }
    }

    first_valid.map(CgroupId::from_str)
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    use tempfile::tempdir;

    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    #[test]
    fn test_parse_cgroup_id_prefers_unified_v2_line() -> TestResult {
        let content = "12:pids:/user.slice/user-1000.slice\n\
                        0::/user.slice/user-1000.slice/session-3.scope\n";
        let id = parse_cgroup_id(content).ok_or(TestError::Missing("v2-Zeile aufgelöst"))?;
        assert_eq!(id.as_str(), "/user.slice/user-1000.slice/session-3.scope");
        Ok(())
    }

    #[test]
    fn test_parse_cgroup_id_falls_back_to_first_v1_line() -> TestResult {
        let content = "4:memory:/user.slice/user-1000.slice\n\
                        7:cpu:/user.slice/user-1000.slice\n";
        let id = parse_cgroup_id(content).ok_or(TestError::Missing("erste v1-Zeile aufgelöst"))?;
        assert_eq!(id.as_str(), "/user.slice/user-1000.slice");
        Ok(())
    }

    #[test]
    fn test_parse_cgroup_id_empty_content_is_none() {
        assert_eq!(parse_cgroup_id(""), None);
    }

    #[test]
    fn test_parse_cgroup_id_skips_lines_with_empty_path() -> TestResult {
        let content = "0::\n4:memory:/real.slice\n";
        let id = parse_cgroup_id(content)
            .ok_or(TestError::Missing("Zeile mit leerem Pfad übersprungen"))?;
        assert_eq!(id.as_str(), "/real.slice");
        Ok(())
    }

    /// Baut `root/<pid>/fd/<fd>` als Symlink auf `socket:[<inode>]` — das
    /// procfs-Muster für einen Socket-Deskriptor, ohne dass "socket:[..]"
    /// selbst ein reales Ziel sein muss (siehe Moduldokumentation).
    #[cfg(unix)]
    fn write_socket_fd(root: &Path, pid: u32, fd: u32, inode: u64) -> TestResult {
        let fd_dir = root.join(pid.to_string()).join("fd");
        fs::create_dir_all(&fd_dir).map_err(ctx("fd-Verzeichnis anlegen"))?;
        symlink(format!("socket:[{inode}]"), fd_dir.join(fd.to_string()))
            .map_err(ctx("Socket-Symlink anlegen"))?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_resolve_owners_finds_pid_owning_inode() -> TestResult {
        let dir = tempdir().map_err(ctx("tempdir"))?;
        write_socket_fd(dir.path(), 1000, 3, 12345)?;
        let scope = ReadScope::from_roots([dir.path().to_path_buf()]);

        let inodes: HashSet<u64> = [12345].into_iter().collect();
        let owners = resolve_owners(&scope, dir.path(), &inodes);

        assert_eq!(owners.get(&12345), Some(&1000));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_resolve_owners_skips_process_with_missing_fd_directory() -> TestResult {
        let dir = tempdir().map_err(ctx("tempdir"))?;
        // `2000` existiert als PID-Verzeichnis, aber ohne lesbares `fd` —
        // dieselbe Fehlerbahn wie eine fehlende Leseberechtigung.
        fs::create_dir_all(dir.path().join("2000")).map_err(ctx("pid-Verzeichnis anlegen"))?;
        write_socket_fd(dir.path(), 1000, 3, 12345)?;
        let scope = ReadScope::from_roots([dir.path().to_path_buf()]);

        let inodes: HashSet<u64> = [12345, 99999].into_iter().collect();
        let owners = resolve_owners(&scope, dir.path(), &inodes);

        assert_eq!(owners.get(&12345), Some(&1000));
        assert_eq!(owners.get(&99999), None);
        Ok(())
    }

    #[test]
    fn test_resolve_owners_empty_inode_set_returns_empty_map() -> TestResult {
        let dir = tempdir().map_err(ctx("tempdir"))?;
        let scope = ReadScope::from_roots([dir.path().to_path_buf()]);
        let owners = resolve_owners(&scope, dir.path(), &HashSet::new());
        assert!(owners.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_read_actor_resolves_uid_and_cgroup() -> TestResult {
        let dir = tempdir().map_err(ctx("tempdir"))?;
        let pid_dir = dir.path().join("1000");
        fs::create_dir_all(&pid_dir).map_err(ctx("pid-Verzeichnis anlegen"))?;
        fs::write(
            pid_dir.join("status"),
            "Name:\tsshd\nUid:\t1000\t1000\t1000\t1000\n",
        )
        .map_err(ctx("status schreiben"))?;
        fs::write(pid_dir.join("cgroup"), "0::/user.slice/user-1000.slice\n")
            .map_err(ctx("cgroup schreiben"))?;
        let scope = ReadScope::from_roots([dir.path().to_path_buf()]);

        let actor =
            read_actor(&scope, dir.path(), 1000).ok_or(TestError::Missing("Actor auflösbar"))?;
        assert_eq!(actor.uid, 1000);
        assert_eq!(actor.auid, None);
        // PL-100 WP0.15: die besitzende pid geht nicht mehr verloren.
        assert_eq!(actor.process, ProcessContext::from_pid(1000));
        assert_eq!(actor.process.as_ref().map(|p| p.pid), Some(1000));
        assert_eq!(
            actor.cgroup.map(|c| c.as_str().to_owned()),
            Some("/user.slice/user-1000.slice".to_owned())
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_read_actor_missing_cgroup_file_still_resolves_uid_with_none_cgroup() -> TestResult {
        let dir = tempdir().map_err(ctx("tempdir"))?;
        let pid_dir = dir.path().join("1000");
        fs::create_dir_all(&pid_dir).map_err(ctx("pid-Verzeichnis anlegen"))?;
        fs::write(pid_dir.join("status"), "Uid:\t1000\t1000\t1000\t1000\n")
            .map_err(ctx("status schreiben"))?;
        // Keine `cgroup`-Datei angelegt.
        let scope = ReadScope::from_roots([dir.path().to_path_buf()]);

        let actor = read_actor(&scope, dir.path(), 1000)
            .ok_or(TestError::Missing("UID allein reicht für Actor"))?;
        assert_eq!(actor.uid, 1000);
        assert_eq!(actor.cgroup, None);
        Ok(())
    }

    #[test]
    fn test_read_actor_missing_status_file_returns_none() -> TestResult {
        let dir = tempdir().map_err(ctx("tempdir"))?;
        fs::create_dir_all(dir.path().join("1000")).map_err(ctx("pid-Verzeichnis anlegen"))?;
        let scope = ReadScope::from_roots([dir.path().to_path_buf()]);

        assert_eq!(read_actor(&scope, dir.path(), 1000), None);
        Ok(())
    }

    /// `stat`-Datei eines Fixture-Prozesses: Feld 22 trägt `start`.
    fn write_stat(root: &Path, pid: u32, name: &[u8], start: u64) -> TestResult {
        let pid_dir = root.join(pid.to_string());
        fs::create_dir_all(&pid_dir).map_err(ctx("pid-Verzeichnis anlegen"))?;
        let mut content = format!("{pid} (").into_bytes();
        content.extend_from_slice(name);
        content.extend_from_slice(format!(") S {}{start} 4096 1\n", "0 ".repeat(18)).as_bytes());
        fs::write(pid_dir.join("stat"), content).map_err(ctx("stat schreiben"))
    }

    /// Prozess mit `status`, `stat` und `comm`.
    fn write_process(root: &Path, pid: u32, comm: &[u8], start: u64) -> TestResult {
        write_stat(root, pid, comm, start)?;
        let pid_dir = root.join(pid.to_string());
        let mut status = b"Name:\t".to_vec();
        status.extend_from_slice(comm);
        status.extend_from_slice(b"\nUid:\t1000\t1000\t1000\t1000\n");
        fs::write(pid_dir.join("status"), status).map_err(ctx("status schreiben"))?;
        let mut line = comm.to_vec();
        line.push(b'\n');
        fs::write(pid_dir.join("comm"), line).map_err(ctx("comm schreiben"))
    }

    fn candidate(start: Option<u64>) -> Candidate {
        Candidate { pid: 1000, start }
    }

    #[test]
    fn test_read_start_ticks_skips_a_name_with_closing_parenthesis() -> TestResult {
        let dir = tempdir().map_err(ctx("tempdir"))?;
        let scope = ReadScope::from_roots([dir.path().to_path_buf()]);
        for name in [b"sshd".as_slice(), b"a) S 1 (b", b"\xff) "] {
            write_stat(dir.path(), 1000, name, 4_711)?;
            assert_eq!(read_start_ticks(&scope, dir.path(), 1000), Some(4_711));
        }
        fs::write(dir.path().join("1000").join("stat"), "1000 (sshd) S 1 1")
            .map_err(ctx("abgeschnittene stat-Datei"))?;
        assert_eq!(read_start_ticks(&scope, dir.path(), 1000), None);
        Ok(())
    }

    #[test]
    fn test_read_owner_names_the_program_only_for_an_unchanged_start_time() -> TestResult {
        let dir = tempdir().map_err(ctx("tempdir"))?;
        let scope = ReadScope::from_roots([dir.path().to_path_buf()]);
        write_process(dir.path(), 1000, b"nginx", 77)?;

        let actor = read_owner(&scope, dir.path(), candidate(Some(77)))
            .ok_or(TestError::Missing("Besitzer"))?;
        assert_eq!(actor.uid, 1000);
        let process = actor.process.ok_or(TestError::Missing("Prozess"))?;
        assert_eq!(process.pid, 1000);
        assert_eq!(process.comm.as_deref(), Some("nginx"));
        assert_eq!(process.start_boottime_ns, None);

        // Wiederverwendete PID bzw. nie bestätigte Startzeit.
        assert_eq!(read_owner(&scope, dir.path(), candidate(Some(76))), None);
        assert_eq!(read_owner(&scope, dir.path(), candidate(None)), None);
        Ok(())
    }

    #[test]
    fn test_read_owner_without_a_name_stays_resolved() -> TestResult {
        let dir = tempdir().map_err(ctx("tempdir"))?;
        let scope = ReadScope::from_roots([dir.path().to_path_buf()]);
        write_process(dir.path(), 1000, b"", 77)?;
        let empty = read_owner(&scope, dir.path(), candidate(Some(77)))
            .ok_or(TestError::Missing("Besitzer"))?;
        assert_eq!(empty.process.and_then(|process| process.comm), None);

        fs::remove_file(dir.path().join("1000").join("comm")).map_err(ctx("comm entfernen"))?;
        let missing = read_owner(&scope, dir.path(), candidate(Some(77)))
            .ok_or(TestError::Missing("Besitzer"))?;
        assert_eq!(missing.process.and_then(|process| process.comm), None);
        Ok(())
    }

    /// Ein Prozess wählt seinen Namen selbst; ungültiges UTF-8 darf auch die
    /// UID nicht verbergen.
    #[test]
    fn test_process_name_is_escaped_and_bounded() -> TestResult {
        let dir = tempdir().map_err(ctx("tempdir"))?;
        let scope = ReadScope::from_roots([dir.path().to_path_buf()]);
        let cases: [(&[u8], &str); 6] = [
            (b"a b\\c", "a b\\c"),
            (b"a\nb\x1b", "a\\u{000a}b\\u{001b}"),
            (b"x\xff", "x\\u{fffd}"),
            ("\u{202e}x".as_bytes(), "\\u{202e}x"),
            (b"0123456789abcdefXYZ", "0123456789abcdef"),
            // Sechs Ersatzformen zu acht Zeichen passen nicht; nach dreien
            // (24 Zeichen) wird gekürzt, nie innerhalb einer Form.
            (b"\x01\x02\x03\x04\x05\x06", "\\u{0001}\\u{0002}\\u{0003}…"),
        ];
        for (raw, expected) in cases {
            write_process(dir.path(), 1000, raw, 77)?;
            let actor = read_owner(&scope, dir.path(), candidate(Some(77)))
                .ok_or(TestError::Missing("Besitzer"))?;
            assert_eq!(actor.uid, 1000);
            let comm = actor
                .process
                .and_then(|process| process.comm)
                .ok_or(TestError::Missing("Prozessname"))?;
            assert_eq!(comm, expected);
            assert!(comm.chars().count() <= ProcessContext::COMM_MAX_CHARS);
        }
        Ok(())
    }

    #[test]
    fn test_only_a_permission_error_counts_as_refusal() {
        use std::io::{Error, ErrorKind};
        assert!(is_refusal(&Error::from(ErrorKind::PermissionDenied)));
        assert!(!is_refusal(&Error::from(ErrorKind::NotFound)));
    }

    #[cfg(unix)]
    #[test]
    fn test_owner_of_an_ended_process_is_not_found() -> TestResult {
        let dir = tempdir().map_err(ctx("tempdir"))?;
        write_socket_fd(dir.path(), 1000, 3, 12345)?;
        write_process(dir.path(), 1000, b"nginx", 77)?;
        // Beendet: PID-Verzeichnis ohne `fd`.
        fs::create_dir_all(dir.path().join("2000")).map_err(ctx("pid-Verzeichnis anlegen"))?;
        let scope = ReadScope::from_roots([dir.path().to_path_buf()]);
        let inodes: HashSet<u64> = [12345, 99999].into_iter().collect();

        let scan = scan_owners(&scope, dir.path(), &inodes);
        assert!(!scan.refused);
        let (actor, owner) = scan.owner_of(&scope, dir.path(), 12345);
        assert!(actor.is_some());
        assert_eq!(owner, ListenerOwner::Resolved);
        assert_eq!(
            scan.owner_of(&scope, dir.path(), 99999),
            (None, ListenerOwner::NotFound)
        );

        // Die PID gehört inzwischen einem anderen Prozess.
        write_process(dir.path(), 1000, b"other", 78)?;
        assert_eq!(
            scan.owner_of(&scope, dir.path(), 12345),
            (None, ListenerOwner::NotFound)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_refused_fd_directory_is_reported_as_no_permission() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempdir().map_err(ctx("tempdir"))?;
        write_socket_fd(dir.path(), 1000, 3, 12345)?;
        let fd_dir = dir.path().join("1000").join("fd");
        fs::set_permissions(&fd_dir, fs::Permissions::from_mode(0o000))
            .map_err(ctx("Rechte entziehen"))?;
        let readable = fs::read_dir(&fd_dir).is_ok();
        let scope = ReadScope::from_roots([dir.path().to_path_buf()]);
        let inodes: HashSet<u64> = [12345].into_iter().collect();
        let scan = scan_owners(&scope, dir.path(), &inodes);
        let owner = scan.owner_of(&scope, dir.path(), 12345);
        // Vor jeder Prüfung zurücksetzen, damit das Verzeichnis löschbar ist.
        fs::set_permissions(&fd_dir, fs::Permissions::from_mode(0o700))
            .map_err(ctx("Rechte zurücksetzen"))?;
        if readable {
            // Als root läuft die Rechteprüfung ins Leere.
            return Ok(());
        }
        assert!(scan.refused);
        assert_eq!(owner, (None, ListenerOwner::NoPermission));
        Ok(())
    }

    /// Scope-Dichtheit: `resolve_owners` durchsucht `root` gar nicht erst,
    /// wenn `root` außerhalb des übergebenen Bereichs liegt — auch dann
    /// nicht, wenn unter `root` tatsächlich auflösbare Daten liegen.
    #[cfg(unix)]
    #[test]
    fn test_resolve_owners_returns_empty_when_root_outside_scope() -> TestResult {
        let real_root = tempdir().map_err(ctx("tempdir für die echte Wurzel"))?;
        let other_root = tempdir().map_err(ctx("tempdir außerhalb des Bereichs"))?;
        write_socket_fd(real_root.path(), 1000, 3, 12345)?;

        let scope = ReadScope::from_roots([other_root.path().to_path_buf()]);
        let inodes: HashSet<u64> = [12345].into_iter().collect();
        let owners = resolve_owners(&scope, real_root.path(), &inodes);

        assert!(owners.is_empty());
        Ok(())
    }
}
