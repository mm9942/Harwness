//! Nennt nach einem Update die laufenden harw-Dienste, die noch die alte
//! Version benutzen, und bietet genau deren Neustart an.
//!
//! # Umfang
//! Betrachtet wird der Hauptprozess jeder Nutzer-Unit `harw*.service` und der
//! losgelöste Gateway aus `<home>/run/harw-gateway.pid`. Systemunits, Dienste
//! mit einer Kopie an anderer Stelle und der Rechner selbst bleiben unberührt.
//!
//! # Unbekannt ist nicht „keine“
//! Lässt sich der Zustand nicht feststellen, sagt die Ausgabe das. Ein Neustart
//! mit unklarem Ausgang wird gemeldet und nie wiederholt.

use std::io::{ErrorKind, IsTerminal};
use std::path::Path;
use std::process::{Command, Stdio};

use harw_install::service_systemd::SystemdServiceManager;

use super::{Installation, RELEASE_BINARIES, UpdateArgs, confirm, swap};
use crate::lifecycle::{GATEWAY_BACKEND_ENV, GATEWAY_SERVICE_NAME, gateway_service_managed};

/// Was nach dem Tausch noch läuft.
#[derive(Debug, Default)]
struct Discovery {
    /// Nutzer-Units mit alter Version.
    units: Vec<String>,
    /// Der losgelöste Gateway läuft mit alter Version.
    detached: bool,
    /// Ein Dienstmanager steuert den Gateway; der losgelöste braucht dann eine
    /// ausdrückliche Angabe.
    managed: bool,
    /// Was sich nicht feststellen ließ.
    unclear: Vec<String>,
}

/// Führt den Dienstschritt nach Installation, Quell-Update oder Rollback aus.
///
/// # Errors
/// Nur wenn ein verlangter Neustart scheiterte oder unklar blieb; die
/// Installation selbst ist dann abgeschlossen.
pub(super) fn after_change(install: &Installation<'_>, args: UpdateArgs) -> Result<(), String> {
    let found = discover(install);
    for unclear in &found.unclear {
        eprintln!("harw: Dienstzustand unbekannt: {unclear}");
    }
    if !found.unclear.is_empty() {
        eprintln!(
            "harw: Ob dort noch die alte Version läuft, ist nicht bekannt; bei Bedarf \
             `{}` ausführen.",
            gateway_restart_command(install, false)
        );
    }
    if found.units.is_empty() && !found.detached {
        if found.unclear.is_empty() {
            println!("Kein laufender harw-Dienst benutzt noch die alte Version.");
        } else if args.restart {
            return Err(incomplete(install, &found.unclear));
        }
        return Ok(());
    }

    println!("Diese Dienste benutzen noch die alte Version:");
    for unit in &found.units {
        println!("  {unit}");
    }
    if found.detached {
        println!("  Gateway als Hintergrundprozess");
    }
    let restart = args.restart
        || (!args.yes
            && std::io::stdin().is_terminal()
            && confirm("Genau diese Dienste jetzt neu starten?", false, "")?);
    if !restart {
        println!("Neustart mit:");
        if !found.units.is_empty() {
            println!("  systemctl --user restart {}", found.units.join(" "));
        }
        if found.detached {
            println!("  {}", gateway_restart_command(install, found.managed));
        }
        return Ok(());
    }

    let mut problems = if args.restart {
        found.unclear
    } else {
        Vec::new()
    };
    // Läuft das Update selbst in einem dieser Dienste, beendet dessen Neustart
    // auch diesen Prozess: der eigene kommt zuletzt.
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let (own, others): (Vec<String>, Vec<String>) = found
        .units
        .into_iter()
        .partition(|unit| in_cgroup(&cgroup, unit));
    restart_units(&others, &mut problems);
    if found.detached {
        match restart_detached(install) {
            Ok(()) => println!("Gateway als Hintergrundprozess neu gestartet."),
            Err(error) => problems.push(error),
        }
    }
    restart_units(&own, &mut problems);
    if problems.is_empty() {
        Ok(())
    } else {
        Err(incomplete(install, &problems))
    }
}

/// Startet jede Unit einmal neu und sammelt, was scheiterte oder unklar blieb.
fn restart_units(units: &[String], problems: &mut Vec<String>) {
    for unit in units {
        match SystemdServiceManager::new().restart_bounded(unit) {
            Ok(()) => println!("{unit} neu gestartet."),
            Err(error) => problems.push(format!("{unit}: {error}")),
        }
    }
}

/// Startet den losgelösten Gateway über das neue `harw`. Nicht im eigenen
/// Prozess: dessen `current_exe` zeigt auf die alte Datei.
fn restart_detached(install: &Installation<'_>) -> Result<(), String> {
    let mut command = Command::new(install.bindir.join("harw"));
    if let Some(home) = install.home_override {
        command.arg("--home").arg(home);
    }
    let status = command
        .args(["gateway", "restart"])
        .env(GATEWAY_BACKEND_ENV, "detached")
        .stdin(Stdio::null())
        .status()
        .map_err(|error| format!("Gateway als Hintergrundprozess: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Gateway als Hintergrundprozess: {status}"))
    }
}

fn gateway_restart_command(install: &Installation<'_>, force_detached: bool) -> String {
    let mut command = String::new();
    if force_detached {
        command.push_str(GATEWAY_BACKEND_ENV);
        command.push_str("=detached ");
    }
    command.push_str("harw ");
    if let Some(home) = install.home_override {
        let home = home.display().to_string().replace('\'', r"'\''");
        command.push_str(&format!("--home '{home}' "));
    }
    command.push_str("gateway restart");
    command
}

fn incomplete(install: &Installation<'_>, problems: &[String]) -> String {
    let back = if swap::has_record(&install.bindir) {
        " `harw update --rollback` holt die vorige Version zurück."
    } else {
        ""
    };
    format!(
        "Die Installation ist abgeschlossen, aber der Neustart ist unklar: {}. Er wird nicht \
         wiederholt; bitte den Zustand dieser Dienste prüfen.{back}",
        problems.join("; ")
    )
}

fn discover(install: &Installation<'_>) -> Discovery {
    let mut found = Discovery::default();
    let bindir = match install.bindir.canonicalize() {
        Ok(bindir) => bindir,
        Err(error) => {
            found
                .unclear
                .push(format!("{} nicht auflösbar: {error}", install.bindir.display()));
            return found;
        }
    };
    if !Path::new("/proc/self/stat").exists() {
        found
            .unclear
            .push("dieses System hat kein /proc".to_owned());
        return found;
    }
    let mut unit_pids = Vec::new();
    match gateway_service_managed() {
        Ok(true) => {
            found.managed = true;
            match user_units() {
                Ok(units) => {
                    for (unit, pid) in units {
                        unit_pids.push(pid);
                        match process_state(pid, &bindir) {
                            Ok(true) => found.units.push(unit),
                            Ok(false) => {}
                            Err(error) => found.unclear.push(format!("{unit}: {error}")),
                        }
                    }
                }
                Err(error) => found.unclear.push(error),
            }
        }
        // Hier läuft systemd, aber die Umgebung wählt es ab: es kann alte
        // Nutzer-Units geben, die niemand gefragt hat.
        Ok(false) if Path::new("/run/systemd/system").is_dir() => found.unclear.push(format!(
            "Nutzer-Units nicht geprüft, weil {GATEWAY_BACKEND_ENV} systemd abwählt; ansehen mit \
             `systemctl --user status 'harw*.service'`"
        )),
        // Ohne laufendes systemd gibt es keine Nutzer-Units.
        Ok(false) => {}
        Err(error) => found.unclear.push(error),
    }
    let detached = detached_gateway(install.home).and_then(|pid| match pid {
        Some(pid) if !unit_pids.contains(&pid) => process_state(pid, &bindir),
        _ => Ok(false),
    });
    match detached {
        Ok(old) => found.detached = old,
        Err(error) => found
            .unclear
            .push(format!("Gateway als Hintergrundprozess: {error}")),
    }
    found
}

/// Die laufenden Nutzer-Units `harw*.service` mit ihrem Hauptprozess.
fn user_units() -> Result<Vec<(String, u32)>, String> {
    let output = Command::new("systemctl")
        .args([
            "--user",
            "show",
            "harw*.service",
            "--property=Id",
            "--property=MainPID",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("systemctl --user nicht ausführbar: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "systemctl --user antwortet nicht ({})",
            output.status
        ));
    }
    parse_units(&String::from_utf8_lossy(&output.stdout))
}

/// Liest `systemctl show`: je Unit ein Block, Blöcke durch Leerzeilen getrennt,
/// Eigenschaften in beliebiger Reihenfolge. `MainPID=0` heißt: läuft nicht.
fn parse_units(text: &str) -> Result<Vec<(String, u32)>, String> {
    let mut units: Vec<(String, u32)> = Vec::new();
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    for block in lines.split(|line| line.is_empty()) {
        if block.is_empty() {
            continue;
        }
        let property = |name: &str| {
            block
                .iter()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
        };
        let (Some(unit), Some(Ok(pid))) = (
            property("Id").filter(|unit| !unit.is_empty()),
            property("MainPID").map(str::parse::<u32>),
        ) else {
            return Err("Antwort von systemctl --user nicht lesbar".to_owned());
        };
        if pid != 0 && !units.iter().any(|(known, _)| known == unit) {
            units.push((unit.to_owned(), pid));
        }
    }
    Ok(units)
}

/// Die PID des losgelösten Gateways, sofern sie noch einem Gateway gehört.
fn detached_gateway(home: &Path) -> Result<Option<u32>, String> {
    let path = home.join("run").join(format!("{GATEWAY_SERVICE_NAME}.pid"));
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("PID-Datei nicht lesbar: {error}")),
    };
    let pid = match text.trim().parse::<u32>() {
        Ok(pid) if pid != 0 => pid,
        _ => return Err("PID-Datei ohne gültige PID".to_owned()),
    };
    match std::fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(cmdline) => Ok(is_gateway(&cmdline).then_some(pid)),
        Err(_) if process_gone(pid) => Ok(None),
        Err(error) => Err(format!("Prozess {pid} nicht lesbar: {error}")),
    }
}

/// Ob die NUL-getrennte Befehlszeile das Argument `gateway` enthält.
fn is_gateway(cmdline: &[u8]) -> bool {
    cmdline
        .split(|byte| *byte == 0)
        .skip(1)
        .any(|argument| argument == b"gateway")
}

/// `Ok(true)`, wenn `pid` ein inzwischen ersetztes Programm aus `bindir`
/// ausführt; ein beendeter oder fremder Prozess ist `Ok(false)`.
///
/// # Errors
/// Die Programmdatei ließ sich nicht feststellen.
fn process_state(pid: u32, bindir: &Path) -> Result<bool, String> {
    if pid == std::process::id() {
        return Ok(false);
    }
    let link = format!("/proc/{pid}/exe");
    let unreadable = |error: std::io::Error| {
        if process_gone(pid) {
            Ok(false)
        } else {
            Err(format!("Programm von Prozess {pid} nicht lesbar: {error}"))
        }
    };
    let exe = match std::fs::read_link(&link) {
        Ok(exe) => exe,
        Err(error) => return unreadable(error),
    };
    let Some(binary) = installed_binary(&exe, bindir) else {
        return Ok(false);
    };
    // Der Link führt auch nach dem Umbenennen oder Löschen zur laufenden Datei.
    let running = match std::fs::metadata(&link) {
        Ok(running) => running,
        Err(error) => return unreadable(error),
    };
    match std::fs::metadata(bindir.join(binary)) {
        Ok(installed) => Ok(!same_file(&running, &installed)),
        // Der jetzige Satz enthält dieses Programm nicht mehr.
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
        Err(error) => Err(format!("{binary} nicht prüfbar: {error}")),
    }
}

fn process_gone(pid: u32) -> bool {
    std::fs::symlink_metadata(format!("/proc/{pid}"))
        .is_err_and(|error| error.kind() == ErrorKind::NotFound)
}

#[cfg(unix)]
fn same_file(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (left.dev(), left.ino()) == (right.dev(), right.ino())
}

#[cfg(not(unix))]
fn same_file(_left: &std::fs::Metadata, _right: &std::fs::Metadata) -> bool {
    false
}

/// Das Release-Programm, zu dem `exe` gehört oder vor dem Tausch gehörte.
///
/// Nach dem Umbenennen nennt `/proc/<pid>/exe` `<bindir>/harw.old`,
/// `<bindir>/harw (deleted)` oder einen Pfad im Staging-Verzeichnis. Andere
/// Unterverzeichnisse wie `.runners/` enthalten eigene Kopien und zählen nicht.
fn installed_binary(exe: &Path, bindir: &Path) -> Option<&'static str> {
    let relative = exe.strip_prefix(bindir).ok()?;
    let mut parents = relative.parent()?.components();
    if let Some(first) = parents.next()
        && !first
            .as_os_str()
            .to_string_lossy()
            .starts_with(".harw-update-")
    {
        return None;
    }
    let name = relative.file_name()?.to_str()?;
    let name = name.strip_suffix(" (deleted)").unwrap_or(name);
    let name = name.strip_suffix(".old").unwrap_or(name);
    RELEASE_BINARIES
        .into_iter()
        .find(|binary| *binary == name)
}

/// Ob `/proc/self/cgroup` einen Pfad durch `unit` nennt.
fn in_cgroup(cgroup: &str, unit: &str) -> bool {
    cgroup
        .lines()
        .filter_map(|line| line.splitn(3, ':').nth(2))
        .any(|path| path.split('/').any(|segment| segment == unit))
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn units_are_read_in_any_property_order() -> TestResult {
        let text = "Id=harw-gateway.service\nMainPID=42\n\n\
                    MainPID=0\nId=harw-serve.service\n\n\
                    MainPID=7\nId=harw-web.service\n";
        assert_eq!(
            parse_units(text)?,
            [
                ("harw-gateway.service".to_owned(), 42),
                ("harw-web.service".to_owned(), 7),
            ]
        );
        assert!(parse_units("")?.is_empty());
        Ok(())
    }

    #[test]
    fn an_unreadable_answer_is_not_an_empty_one() {
        for text in [
            "Id=harw-gateway.service\n",
            "MainPID=42\n",
            "Id=harw-gateway.service\nMainPID=\n",
            "Id=\nMainPID=42\n",
            "unexpected\n",
        ] {
            assert!(parse_units(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn only_binaries_of_this_installation_count() {
        let bindir = Path::new("/home/u/.local/bin");
        for (exe, expected) in [
            ("/home/u/.local/bin/harw", Some("harw")),
            ("/home/u/.local/bin/harw.old", Some("harw")),
            ("/home/u/.local/bin/harw (deleted)", Some("harw")),
            ("/home/u/.local/bin/harw.old (deleted)", Some("harw")),
            (
                "/home/u/.local/bin/.harw-update-9-0/previous/killer.old (deleted)",
                Some("killer"),
            ),
            ("/home/u/.local/bin/python3", None),
            ("/home/u/.local/bin/harw-other", None),
            ("/home/u/.local/bin/.runners/t/1.0.0/harw-agent-runner", None),
            ("/usr/bin/harw", None),
            ("/home/u/.local/binary/harw", None),
        ] {
            assert_eq!(installed_binary(Path::new(exe), bindir), expected, "{exe}");
        }
    }

    #[test]
    fn own_unit_is_found_in_the_cgroup_path() {
        let cgroup = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/\
                      harw-gateway.service/harw-main\n";
        assert!(in_cgroup(cgroup, "harw-gateway.service"));
        assert!(!in_cgroup(cgroup, "harw-serve.service"));
        assert!(!in_cgroup(cgroup, "gateway.service"));
        assert!(!in_cgroup("", "harw-gateway.service"));
    }

    #[test]
    fn only_a_gateway_command_line_counts() {
        assert!(is_gateway(b"/opt/harw\0gateway\0"));
        assert!(!is_gateway(b"gateway\0serve\0"));
        assert!(!is_gateway(b""));
    }

    #[test]
    fn a_missing_pid_file_means_no_detached_gateway() -> TestResult {
        let home = tempfile::tempdir()?;
        assert_eq!(detached_gateway(home.path())?, None);
        std::fs::create_dir(home.path().join("run"))?;
        std::fs::write(home.path().join("run/harw-gateway.pid"), "garbage")?;
        assert!(detached_gateway(home.path()).is_err());
        Ok(())
    }
}
