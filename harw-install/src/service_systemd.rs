//! systemd-User-Service-Manager (Linux).
//!
//! Spezifikationsquelle: `docs/design/CONTRACT-setup-install.md`, Abschnitt
//! `harw-install / src/service.rs` (Unterpunkt `service_systemd.rs`).
//!
//! # Verantwortung
//! Dieses Modul besitzt die Linux-spezifische Implementierung von
//! [`crate::service::ServiceManager`] auf Basis von systemd-User-Units. Es
//! rendert eine `.service`-Unit rein (ohne I/O) und führt Installation,
//! Statusabfrage und Deinstallation über `systemctl --user` aus. Die
//! Deinstallation ist idempotent: `systemctl --user disable --now` (eine nicht
//! geladene bzw. nicht existierende Unit wird ignoriert), danach wird die
//! Unit-Datei gelöscht und `systemctl --user daemon-reload` ausgeführt;
//! optional räumt [`SystemdServiceManager::uninstall_with_runtime_dir`] die
//! nach dem Dienst benannten Einträge im `run/`-Verzeichnis auf.
//!
//! # Exportierte Typen
//! - [`SystemdServiceManager`]: die konkrete Manager-Implementierung.
//!
//! # Fehlerbehandlung
//! Alle seiteneffekt-behafteten Operationen liefern
//! [`crate::error::ServiceError`].
//!
//! # Concurrency
//! [`SystemdServiceManager`] ist zustandslos, `Send + Sync`. `install`/
//! `uninstall`/`status` starten kurzlebige Subprozesse und warten synchron auf
//! deren Ende.
//!
//! # Examples
//! ```rust,no_run
//! use harw_install::service::{ServiceManager, ServiceSpec};
//! use harw_install::service_systemd::SystemdServiceManager;
//! use std::path::PathBuf;
//!
//! let mgr = SystemdServiceManager::new();
//! let spec = ServiceSpec {
//!     name: "harw".to_owned(),
//!     exec: vec!["/usr/bin/harw".to_owned(), "serve".to_owned()],
//!     working_dir: PathBuf::from("/var/lib/harw"),
//!     env: vec![],
//!     restart_sec: 5,
//! };
//! println!("{}", mgr.render_unit(&spec));
//! ```

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::error::ServiceError;
use crate::service::{ServiceKind, ServiceManager, ServiceSpec, ServiceStatus};

/// systemd-User-Service-Manager.
///
/// # Description
/// Implementiert [`ServiceManager`] für Linux über `systemctl --user`. Die
/// Unit-Datei wird unter `~/.config/systemd/user/<name>.service` abgelegt.
///
/// # Concurrency
/// Zustandslos, `Send + Sync`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemdServiceManager;

impl SystemdServiceManager {
    /// Erzeugt einen neuen [`SystemdServiceManager`].
    ///
    /// # Returns
    /// Eine zustandslose Instanz.
    pub fn new() -> Self {
        SystemdServiceManager
    }

    /// Restarts one validated user unit for the enrollment service. Waits up
    /// to 30 seconds for `systemctl`, then terminates and reaps it on timeout.
    ///
    /// # Errors
    /// Returns an error for an invalid unit, a failed restart or a timeout.
    pub fn restart_bounded(&self, name: &str) -> Result<(), ServiceError> {
        validate_service_name(name)?;
        let args = ["restart", name];
        let failed = |detail| ServiceError::Command {
            command: format!("systemctl --user {}", args.join(" ")),
            detail,
        };
        let mut child = Self::user_command(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| failed(error.to_string()))?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let outcome = loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(status)) => return Err(failed(status.to_string())),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                Ok(None) => break failed("Zeitüberschreitung".to_owned()),
                Err(error) => break failed(error.to_string()),
            }
        };
        let _ = child.kill();
        let _ = child.wait();
        Err(outcome)
    }

    /// Berechnet den Pfad der Unit-Datei für einen Dienstnamen.
    ///
    /// # Errors
    /// - [`ServiceError::Io`]: wenn das Home-Verzeichnis nicht bestimmbar ist.
    fn unit_path(name: &str) -> Result<PathBuf, ServiceError> {
        let home = home_dir().ok_or_else(|| ServiceError::Io {
            path: "$HOME".to_owned(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Home-Verzeichnis nicht bestimmbar",
            ),
        })?;
        Ok(unit_path_in(&home, name))
    }

    /// Führt `systemctl --user <args…>` aus (ohne Prüfung des Exit-Status).
    ///
    /// # Errors
    /// - [`ServiceError::Command`]: wenn der Prozess nicht startbar ist.
    fn systemctl(args: &[&str]) -> Result<std::process::Output, ServiceError> {
        let output = Self::user_command(args)
            .output()
            .map_err(|e| ServiceError::Command {
                command: format!("systemctl --user {}", args.join(" ")),
                detail: e.to_string(),
            })?;
        Ok(output)
    }

    fn user_command(args: &[&str]) -> Command {
        let mut command = Command::new("systemctl");
        command.arg("--user").args(args);
        command
    }

    /// Deinstalliert den Dienst und räumt zusätzlich Laufzeitdateien auf.
    ///
    /// # Description
    /// Wie [`ServiceManager::uninstall`] (`systemctl --user disable --now`,
    /// Unit-Datei löschen, `daemon-reload`); danach werden in `run_dir` die
    /// nach dem Dienst benannten Laufzeiteinträge `<name>.pid` und
    /// `<name>.sock` entfernt (siehe `runtime_entries`). Das Verzeichnis selbst
    /// und alle anderen Einträge bleiben unangetastet. Fehlende Dateien gelten
    /// als bereits entfernt.
    ///
    /// Hinweis: `install` dieses Backends schreibt selbst nichts nach `run/`;
    /// die Einträge stammen ggf. vom gestarteten Dienst bzw. vom PID-Rückfall
    /// der CLI (`<home>/run/<name>.pid`) und würden sonst verwaist liegen
    /// bleiben.
    ///
    /// # Arguments
    /// - `name` (`&str`): Dienstname (= Unit-Name ohne `.service`).
    /// - `run_dir` (`&Path`): Laufzeitverzeichnis, typisch `<harw-home>/run`.
    ///
    /// # Errors
    /// - [`ServiceError::Command`]: wenn `disable --now` mit einem anderen
    ///   Fehler als „nicht geladen/existiert nicht" scheitert oder
    ///   `daemon-reload` fehlschlägt.
    /// - [`ServiceError::Io`]: wenn ein vorhandener Eintrag nicht löschbar ist.
    pub fn uninstall_with_runtime_dir(
        &self,
        name: &str,
        run_dir: &Path,
    ) -> Result<(), ServiceError> {
        self.uninstall(name)?;
        remove_files_if_present(&runtime_entries(run_dir, name))
    }
}

impl ServiceManager for SystemdServiceManager {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Systemd
    }

    fn render_unit(&self, spec: &ServiceSpec) -> String {
        render_systemd_unit(spec)
    }

    fn install(&self, spec: &ServiceSpec) -> Result<(), ServiceError> {
        let path = Self::unit_path(&spec.name)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| ServiceError::Io {
                path: parent.display().to_string(),
                source: e,
            })?;
        }
        std::fs::write(&path, self.render_unit(spec)).map_err(|e| ServiceError::Io {
            path: path.display().to_string(),
            source: e,
        })?;
        let out = Self::systemctl(&["enable", "--now", &spec.name])?;
        if !out.status.success() {
            return Err(ServiceError::Command {
                command: format!("systemctl --user enable --now {}", spec.name),
                detail: String::from_utf8_lossy(&out.stderr).into_owned(),
            });
        }
        Ok(())
    }

    fn status(&self, name: &str) -> Result<ServiceStatus, ServiceError> {
        let out = Self::systemctl(&["is-active", name])?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let state = stdout.trim();
        match state {
            "active" => Ok(ServiceStatus::Running),
            "inactive" | "failed" | "deactivating" | "activating" | "reloading" => {
                Ok(ServiceStatus::Stopped)
            }
            _ => Ok(ServiceStatus::NotInstalled),
        }
    }

    /// Deaktiviert und stoppt die Unit, entfernt die Unit-Datei und lädt die
    /// systemd-Konfiguration neu (idempotent).
    ///
    /// `systemctl --user disable --now <name>`; ist die Unit nicht geladen
    /// bzw. existiert sie nicht, wird das ignoriert. Danach wird
    /// `~/.config/systemd/user/<name>.service` gelöscht (fehlt sie, ist das
    /// kein Fehler) und `systemctl --user daemon-reload` ausgeführt; dessen
    /// Scheitern ist ein Fehler.
    fn uninstall(&self, name: &str) -> Result<(), ServiceError> {
        let path = Self::unit_path(name)?;
        let args = disable_args(name);
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = Self::systemctl(&arg_refs)?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !out.status.success() && !is_unit_missing(out.status.code(), &stderr) {
            return Err(ServiceError::Command {
                command: format!("systemctl --user {}", args.join(" ")),
                detail: stderr.into_owned(),
            });
        }
        remove_files_if_present(&[path])?;
        let reload = daemon_reload_args();
        let reload_refs: Vec<&str> = reload.iter().map(String::as_str).collect();
        let out = Self::systemctl(&reload_refs)?;
        if !out.status.success() {
            return Err(ServiceError::Command {
                command: format!("systemctl --user {}", reload.join(" ")),
                detail: String::from_utf8_lossy(&out.stderr).into_owned(),
            });
        }
        Ok(())
    }

    fn start(&self, name: &str) -> Result<(), ServiceError> {
        self.control(name, "start")
    }

    fn stop(&self, name: &str) -> Result<(), ServiceError> {
        self.control(name, "stop")
    }

    fn restart(&self, name: &str) -> Result<(), ServiceError> {
        self.control(name, "restart")
    }
}

impl SystemdServiceManager {
    fn control(&self, name: &str, action: &str) -> Result<(), ServiceError> {
        self.control_with(name, action, |args| {
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let out = Self::systemctl(&arg_refs)?;
            if !out.status.success() {
                return Err(ServiceError::Command {
                    command: format!("systemctl --user {}", args.join(" ")),
                    detail: String::from_utf8_lossy(&out.stderr).into_owned(),
                });
            }
            Ok(())
        })
    }

    fn control_with(
        &self,
        name: &str,
        action: &str,
        execute: impl FnOnce(&[String]) -> Result<(), ServiceError>,
    ) -> Result<(), ServiceError> {
        validate_service_name(name)?;
        let args = control_args(action, name);
        execute(&args)
    }
}

/// Pfad der Unit-Datei `<home>/.config/systemd/user/<name>.service` (rein).
///
/// # Arguments
/// - `home` (`&Path`): Home-Verzeichnis des Nutzers.
/// - `name` (`&str`): Dienstname (= Unit-Name ohne `.service`).
fn unit_path_in(home: &Path, name: &str) -> PathBuf {
    home.join(".config")
        .join("systemd")
        .join("user")
        .join(format!("{name}.service"))
}

/// Argumente für `systemctl --user disable --now <name>` (rein, ohne
/// Programmnamen und ohne `--user`).
///
/// # Arguments
/// - `name` (`&str`): Dienstname (= Unit-Name ohne `.service`).
fn disable_args(name: &str) -> Vec<String> {
    vec!["disable".to_owned(), "--now".to_owned(), name.to_owned()]
}

fn control_args(action: &str, name: &str) -> Vec<String> {
    vec![action.to_owned(), name.to_owned()]
}

fn validate_service_name(name: &str) -> Result<(), ServiceError> {
    if !valid_service_identifier(name) {
        return Err(ServiceError::Unsupported {
            detail: format!("invalid systemd user service name: {name:?}"),
        });
    }
    Ok(())
}

fn valid_service_identifier(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'@' | b'-'))
}

/// Argumente für `systemctl --user daemon-reload` (rein, ohne Programmnamen
/// und ohne `--user`).
fn daemon_reload_args() -> Vec<String> {
    vec!["daemon-reload".to_owned()]
}

/// Erkennt, ob ein fehlgeschlagenes `systemctl --user disable --now` nur
/// „Unit nicht geladen/existiert nicht" bedeutet (rein).
///
/// # Description
/// `disable` meldet eine fehlende Unit-Datei mit „Unit file … does not
/// exist", `stop` eine nicht geladene Unit mit „Unit … not loaded" bzw.
/// Exit-Code 5 (LSB „program is not installed").
///
/// # Arguments
/// - `code` (`Option<i32>`): Exit-Code des Prozesses.
/// - `stderr` (`&str`): Standardfehler von `systemctl`.
fn is_unit_missing(code: Option<i32>, stderr: &str) -> bool {
    if code == Some(5) {
        return true;
    }
    let lower = stderr.to_ascii_lowercase();
    ["does not exist", "not loaded", "not found", "no such file"]
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Laufzeiteinträge eines Dienstes in `run_dir` (rein): `<name>.pid` und
/// `<name>.sock`.
///
/// # Arguments
/// - `run_dir` (`&Path`): Laufzeitverzeichnis, typisch `<harw-home>/run`.
/// - `name` (`&str`): Dienstname.
fn runtime_entries(run_dir: &Path, name: &str) -> Vec<PathBuf> {
    vec![
        run_dir.join(format!("{name}.pid")),
        run_dir.join(format!("{name}.sock")),
    ]
}

/// Löscht die angegebenen Dateien; fehlende Dateien sind kein Fehler.
///
/// # Errors
/// - [`ServiceError::Io`]: beim ersten Löschfehler außer `NotFound`.
fn remove_files_if_present(paths: &[PathBuf]) -> Result<(), ServiceError> {
    for path in paths {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(ServiceError::Io {
                    path: path.display().to_string(),
                    source: e,
                });
            }
        }
    }
    Ok(())
}

/// Rendert eine systemd-User-Unit rein (ohne I/O).
///
/// # Description
/// Erzeugt die `[Unit]`/`[Service]`/`[Install]`-Abschnitte aus `spec`:
/// `ExecStart` aus `spec.exec`, `WorkingDirectory`, je eine `Environment=`-Zeile
/// pro Variable, `Delegate=yes`, `DelegateSubgroup=harw-main`,
/// `Restart=always`, `RestartSec=<restart_sec>`, `LogRateLimitIntervalSec=30s`,
/// `LogRateLimitBurst=500` und `WantedBy=default.target`.
///
/// Die Log-Grenze verwirft im Journal mehr als 500 Zeilen je 30 Sekunden,
/// damit ein Dienst in einer Fehlerschleife weder Journal noch Syslog füllt.
/// systemd liest beide Schlüssel auch in User-Units; je nach Version wendet
/// journald dort aber nur seine hostweite Grenze an. Den eigentlichen Schutz
/// geben deshalb harws eigene Grenzen (`docs/setup/logs.md`).
///
/// `Delegate=yes` (PL-97 E3): der User-Manager übergibt dem Dienst seine
/// eigene cgroup R. `harw serve` (Job-Worker und Verifier) legt darunter je
/// Job eine `harw-job-<attempt>`-cgroup an; die delegierte Wurzel ist dann R
/// (dritter Schritt von `harw_job_runtime::host::resolve_delegated_root`).
/// `DelegateSubgroup=harw-main` (systemd ≥ 254) setzt harw selbst in das
/// Blatt R/harw-main, damit R prozessfrei bleibt und `memory`/`pids` für die
/// Job-cgroups einschaltbar sind (cgroup-v2-Regel „keine internen
/// Prozesse"); der Resolver nimmt dann den Elternknoten R. Älteres systemd
/// ignoriert den Schlüssel mit einer Warnung (harw liegt dann in R, Limits
/// bleiben ggf. teilweise). Eine abweichende Wurzel setzt `[jobs]
/// cgroup_root` oder ein `HARW_CGROUP_ROOT` in `spec.env`.
///
/// # Arguments
/// - `spec` (`&ServiceSpec`): Dienstbeschreibung.
///
/// # Returns
/// Den vollständigen Unit-Text als `String`.
fn render_systemd_unit(spec: &ServiceSpec) -> String {
    let exec_start = spec.exec.join(" ");
    let mut out = String::new();
    out.push_str("[Unit]\n");
    out.push_str(&format!("Description=harw service {}\n", spec.name));
    out.push_str("After=network.target\n\n");
    out.push_str("[Service]\n");
    out.push_str("Type=simple\n");
    out.push_str(&format!("ExecStart={exec_start}\n"));
    out.push_str(&format!(
        "WorkingDirectory={}\n",
        spec.working_dir.display()
    ));
    for (key, value) in &spec.env {
        out.push_str(&format!("Environment={key}={value}\n"));
    }
    out.push_str("Delegate=yes\n");
    // Muss `harw_job_runtime::host::DELEGATE_SUBGROUP` entsprechen.
    out.push_str("DelegateSubgroup=harw-main\n");
    out.push_str("Restart=always\n");
    out.push_str(&format!("RestartSec={}\n", spec.restart_sec));
    // `harw-cli` (`lifecycle::without_log_limits`) erkennt ältere eigene Units
    // am Fehlen genau dieser Zeilen.
    out.push_str("LogRateLimitIntervalSec=30s\n");
    out.push_str("LogRateLimitBurst=500\n\n");
    out.push_str("[Install]\n");
    out.push_str("WantedBy=default.target\n");
    out
}

/// Bestimmt das Home-Verzeichnis aus den Umgebungsvariablen.
///
/// Nutzt `HOME` (Unix) und fällt auf `USERPROFILE` (Windows) zurück.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    fn spec() -> ServiceSpec {
        ServiceSpec {
            name: "harw".to_owned(),
            exec: vec!["/usr/bin/harw".to_owned(), "serve".to_owned()],
            working_dir: PathBuf::from("/var/lib/harw"),
            env: vec![("RUST_LOG".to_owned(), "info".to_owned())],
            restart_sec: 7,
        }
    }

    #[test]
    fn test_render_unit_contains_exec_start_command() {
        let unit = render_systemd_unit(&spec());
        assert!(unit.contains("ExecStart=/usr/bin/harw serve"));
    }

    #[test]
    fn test_render_unit_contains_restart_sec() {
        let unit = render_systemd_unit(&spec());
        assert!(unit.contains("RestartSec=7"));
    }

    #[test]
    fn test_render_unit_contains_environment_line() {
        let unit = render_systemd_unit(&spec());
        assert!(unit.contains("Environment=RUST_LOG=info"));
    }

    #[test]
    fn test_render_unit_contains_wanted_by_and_working_dir() {
        let unit = render_systemd_unit(&spec());
        assert!(unit.contains("WantedBy=default.target"));
        assert!(unit.contains("WorkingDirectory=/var/lib/harw"));
        assert!(unit.contains("Restart=always"));
    }

    #[test]
    fn test_render_unit_delegates_the_cgroup_for_job_cgroups() {
        let unit = render_systemd_unit(&spec());
        assert_eq!(
            unit.lines().filter(|line| *line == "Delegate=yes").count(),
            1,
            "{unit}"
        );
        // Inside [Service], not [Unit]/[Install].
        let service = unit
            .split("[Service]")
            .nth(1)
            .and_then(|rest| rest.split("[Install]").next())
            .unwrap_or_default();
        assert!(service.contains("Delegate=yes\n"), "{unit}");
        // harw selbst in einem Blatt, die Wurzel bleibt prozessfrei.
        assert!(service.contains("DelegateSubgroup=harw-main\n"), "{unit}");
    }

    #[test]
    fn test_render_unit_limits_the_log_rate_inside_the_service_section() {
        let unit = render_systemd_unit(&spec());
        let service = unit
            .split("[Service]")
            .nth(1)
            .and_then(|rest| rest.split("[Install]").next())
            .unwrap_or_default();
        for wanted in ["LogRateLimitIntervalSec=30s", "LogRateLimitBurst=500"] {
            for text in [unit.as_str(), service] {
                assert_eq!(
                    text.lines().filter(|line| *line == wanted).count(),
                    1,
                    "{unit}"
                );
            }
        }
        assert!(
            unit.contains("LogRateLimitBurst=500\n\n[Install]\n"),
            "{unit}"
        );
    }

    #[test]
    fn test_kind_is_systemd() {
        assert_eq!(SystemdServiceManager::new().kind(), ServiceKind::Systemd);
    }

    /// Legt ein eindeutiges temporäres Verzeichnis an.
    fn temp_dir(tag: &str) -> TestResult<PathBuf> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("harw-systemd-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(ctx("temp dir anlegen"))?;
        Ok(dir)
    }

    #[test]
    fn test_unit_path_in_uses_systemd_user_dir() {
        assert_eq!(
            unit_path_in(Path::new("/home/u"), "harw"),
            PathBuf::from("/home/u/.config/systemd/user/harw.service")
        );
    }

    #[test]
    fn test_disable_args_disable_and_stop_unit() {
        assert_eq!(
            disable_args("harw"),
            vec!["disable".to_owned(), "--now".to_owned(), "harw".to_owned()]
        );
    }

    #[test]
    fn test_control_actions_are_user_scoped_and_typed() {
        for action in ["start", "stop", "restart"] {
            assert_eq!(control_args(action, "harw"), vec![action, "harw"]);
        }
    }

    #[test]
    fn test_control_executes_expected_arguments() -> TestResult {
        let mut received = Vec::new();
        SystemdServiceManager::new()
            .control_with("harw.service", "restart", |argv| {
                received = argv.to_vec();
                Ok(())
            })
            .map_err(ctx("control args execute"))?;
        assert_eq!(received, vec!["restart", "harw.service"]);
        Ok(())
    }

    #[test]
    fn test_invalid_service_names_cannot_inject_systemctl_options() {
        for name in [
            "",
            "--help",
            "../harw",
            "harw service",
            "harw\nservice",
            "harw\u{1b}service",
            "harw\0service",
        ] {
            assert!(matches!(
                validate_service_name(name),
                Err(ServiceError::Unsupported { .. })
            ));
        }
        assert!(validate_service_name("harw.service").is_ok());
    }

    #[test]
    fn bounded_restart_rejects_non_unit_arguments_before_starting_systemctl() {
        assert!(matches!(
            SystemdServiceManager::new().restart_bounded("--help"),
            Err(ServiceError::Unsupported { .. })
        ));
    }

    #[test]
    fn test_daemon_reload_args() {
        assert_eq!(daemon_reload_args(), vec!["daemon-reload".to_owned()]);
    }

    #[test]
    fn test_is_unit_missing_recognises_codes_and_messages() {
        assert!(is_unit_missing(Some(5), ""));
        assert!(is_unit_missing(
            Some(1),
            "Failed to disable unit: Unit file harw.service does not exist.\n"
        ));
        assert!(is_unit_missing(
            Some(1),
            "Failed to stop harw.service: Unit harw.service not loaded.\n"
        ));
        assert!(!is_unit_missing(
            Some(1),
            "Failed to connect to bus: No medium found\n"
        ));
        assert!(!is_unit_missing(None, ""));
    }

    #[test]
    fn test_runtime_entries_are_named_after_service() {
        let entries = runtime_entries(Path::new("/h/.harw/run"), "harw-gateway");
        assert_eq!(
            entries,
            vec![
                PathBuf::from("/h/.harw/run/harw-gateway.pid"),
                PathBuf::from("/h/.harw/run/harw-gateway.sock"),
            ]
        );
    }

    #[test]
    fn test_remove_files_if_present_removes_owned_and_keeps_others() -> TestResult {
        let home = temp_dir("remove")?;
        let unit = unit_path_in(&home, "harw");
        let unit_dir = unit.parent().ok_or(TestError::Missing("unit parent"))?;
        std::fs::create_dir_all(unit_dir).map_err(ctx("unit dir anlegen"))?;
        std::fs::write(&unit, "x").map_err(ctx("unit schreiben"))?;
        let run_dir = home.join("run");
        std::fs::create_dir_all(&run_dir).map_err(ctx("run anlegen"))?;
        std::fs::write(run_dir.join("harw.pid"), "42").map_err(ctx("pid"))?;
        std::fs::write(run_dir.join("harw.sock"), "").map_err(ctx("sock"))?;
        std::fs::write(run_dir.join("other.pid"), "7").map_err(ctx("fremd"))?;

        let mut targets = vec![unit.clone()];
        targets.extend(runtime_entries(&run_dir, "harw"));
        remove_files_if_present(&targets).map_err(ctx("erstes Entfernen"))?;

        assert!(!unit.exists());
        assert!(!run_dir.join("harw.pid").exists());
        assert!(!run_dir.join("harw.sock").exists());
        assert!(run_dir.join("other.pid").exists());
        assert!(run_dir.exists());

        // Idempotent: ein zweiter Lauf auf fehlende Dateien ist kein Fehler.
        remove_files_if_present(&targets).map_err(ctx("zweites Entfernen"))?;

        std::fs::remove_dir_all(&home).map_err(ctx("aufräumen"))?;
        Ok(())
    }

    #[test]
    fn test_remove_files_if_present_reports_non_notfound_error() -> TestResult {
        let home = temp_dir("dir-error")?;
        // Ein Verzeichnis lässt sich nicht per remove_file löschen.
        let blocker = home.join("harw.pid");
        std::fs::create_dir_all(&blocker).map_err(ctx("blocker anlegen"))?;
        let result = remove_files_if_present(&[blocker]);
        assert!(matches!(result, Err(ServiceError::Io { .. })));
        std::fs::remove_dir_all(&home).map_err(ctx("aufräumen"))?;
        Ok(())
    }
}
