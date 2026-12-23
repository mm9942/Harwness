//! The installed filesystem probe remains inactive. An explicit Linux
//! disposable-VM mode exercises metadata-only directory watches without
//! fanotify event file descriptors, file contents or process attribution.

#![forbid(unsafe_code)]

mod cli;
#[cfg(test)]
#[allow(
    dead_code,
    reason = "metadata collection fixtures use the one-shot adapter"
)]
mod collect;
mod error;
#[cfg(test)]
#[allow(dead_code, reason = "retained sandbox fixtures for the future source")]
mod landlock;
#[cfg(target_os = "linux")]
mod metadata;
#[cfg(any(test, target_os = "linux"))]
mod sink;
#[cfg(test)]
mod source;
#[cfg(test)]
#[allow(dead_code, reason = "retained watch-plan fixtures")]
mod watch;

#[cfg(test)]
mod push_only_guard;

use std::io::Write as _;
use std::path::Path;
use std::process::ExitCode;

use clap::Parser as _;
use harw_completions::CompletionsSubcommand;

use cli::{Cli, LogLevel};
use error::ProbeError;

/// Einstiegspunkt.
///
/// # Description
/// Parst die Kommandozeile ohne `clap::Parser::parse` (das bei einem Fehler
/// oder `--help`/`--version` selbst `std::process::exit` aufriefe und diese
/// Funktion nie zu ihrem eigenen `ExitCode` zurückkehren ließe),
/// initialisiert `tracing` und delegiert an [`run`].
///
/// # Returns
/// The ordinary service invocation refuses to start any kernel source.
/// Der `completions`-Unterbefehl endet mit `ExitCode::SUCCESS` bzw.
/// `ExitCode::FAILURE`, bevor Socket, Landlock oder Sensoren angefasst werden.
fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            if matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                // Best effort: help/version text is diagnostic output only.
                let _ = write!(std::io::stdout().lock(), "{err}");
                return ExitCode::SUCCESS;
            }
            // Best effort: clap's usage text is diagnostic output only.
            let _ = write!(std::io::stderr().lock(), "{err}");
            return ExitCode::FAILURE;
        }
    };

    init_tracing(cli.log);

    // `completions` läuft vor jedem Socket-, Landlock- oder fanotify-Schritt.
    if let Some(CompletionsSubcommand::Completions(args)) = cli.command.as_ref() {
        return match run_completions(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                tracing::error!(error = %err, "harw-probe-fs completions failed");
                report(&err);
                ExitCode::FAILURE
            }
        };
    }

    // `clap` erzwingt `--sentinel-socket` ohne Unterbefehl bereits
    // (`required = true`); diese Prüfung ist nur die defensive Entpackung
    // des `Option` (siehe `cli`-Moduldoku).
    let Some(sentinel_socket) = cli.sentinel_socket.clone() else {
        let err = <Cli as clap::CommandFactory>::command().error(
            clap::error::ErrorKind::MissingRequiredArgument,
            "the following required argument was not provided: --sentinel-socket <PATH>",
        );
        // Best effort: clap's usage text is diagnostic output only.
        let _ = write!(std::io::stderr().lock(), "{err}");
        return ExitCode::FAILURE;
    };

    match run(cli, &sentinel_socket) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %err, "harw-probe-fs exiting");
            report(&err);
            ExitCode::FAILURE
        }
    }
}

/// Writes one `harw-probe-fs:` diagnostic line to stderr, best effort.
///
/// Arguments: `err` is the error to print. Returns nothing; a failed stderr
/// write has no further channel to report on, so it is discarded on purpose.
fn report(err: &impl std::fmt::Display) {
    let _ = writeln!(std::io::stderr().lock(), "harw-probe-fs: {err}");
}

/// Initialisiert den globalen `tracing`-Subscriber.
///
/// # Description
/// Muss genau einmal aufgerufen werden, als erste Anweisung nach dem
/// Parsen der Kommandozeile. Die angeforderte Stufe wird unverändert
/// verwendet, nie stillschweigend reduziert — siehe [`cli::LogLevel`]-
/// Moduldoku für die Begründung, warum ein ungültiger Rohwert diese
/// Funktion nie erreicht.
///
/// # Arguments
/// - `level` (`cli::LogLevel`): die über `--log` angeforderte Stufe.
///
/// # Panics
/// Panics, falls bereits ein globaler Subscriber installiert ist (nur
/// erreichbar, wenn diese Funktion zweimal aufgerufen wird — ein
/// Programmierfehler).
fn init_tracing(level: LogLevel) {
    use tracing_subscriber::EnvFilter;

    let filter =
        EnvFilter::try_new(level.as_filter_directive()).unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
}

/// Führt den `completions`-Unterbefehl aus.
///
/// # Description
/// Schreibt das Completion-Skript nach stdout oder installiert bzw. entfernt
/// es (siehe `harw_completions::run_completions`). Berührt weder Socket
/// noch Landlock noch fanotify.
///
/// # Arguments
/// - `args` (`&harw_completions::CompletionsArgs`): die geparsten
///   Unterbefehls-Argumente.
///
/// # Errors
/// [`error::ProbeError::Completions`], wenn Erzeugung, Installation oder das
/// Schreiben nach stdout scheitert.
fn run_completions(args: &harw_completions::CompletionsArgs) -> Result<(), ProbeError> {
    harw_completions::run_completions(
        &mut <Cli as clap::CommandFactory>::command(),
        "harw-probe-fs",
        args,
        &harw_completions::HomeEnv::from_process(),
        &mut std::io::stdout().lock(),
    )?;
    Ok(())
}

/// Old service invocations and non-Linux targets never enter the collector.
fn run(cli: Cli, sentinel_socket: &Path) -> Result<(), ProbeError> {
    #[cfg(target_os = "linux")]
    if cli.metadata_only {
        return metadata::run(&cli, sentinel_socket);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (cli, sentinel_socket);
    Err(ProbeError::FanotifySourceUnavailable)
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use crate::cli::Cli;
    use crate::test_support::{TestError, TestResult, ctx};

    /// Die ausgelieferte Zielunit (kanonische Quelle `deploy/systemd/`).
    const DOD_TARGET: &str = include_str!("../../../../deploy/systemd/harw-dod.target");
    /// Die ausgelieferte Unit dieser Sonde.
    const PROBE_UNIT: &str = include_str!("../../../../deploy/systemd/harw-probe-fs.service");

    /// Alle Werte von `key` (Zeilen `key=…` außerhalb von Kommentaren).
    fn values<'a>(unit: &'a str, key: &str) -> Vec<&'a str> {
        unit.lines()
            .map(str::trim)
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.split_once('='))
            .filter(|(name, _)| name.trim() == key)
            .map(|(_, value)| value.trim())
            .collect()
    }

    /// F1: the installed target has no path to a privileged filesystem probe.
    #[test]
    fn test_filesystem_probe_has_no_privileged_start_path() {
        let wants: Vec<&str> = values(DOD_TARGET, "Wants")
            .into_iter()
            .flat_map(str::split_whitespace)
            .collect();
        assert!(!wants.contains(&"harw-probe-fs.service"), "{wants:?}");
        let after: Vec<&str> = values(DOD_TARGET, "After")
            .into_iter()
            .flat_map(str::split_whitespace)
            .collect();
        assert!(!after.contains(&"harw-probe-fs.service"), "{after:?}");
        assert!(
            !wants.iter().any(|unit| unit.starts_with("harw-warden")),
            "the target never pulls in the Warden: {wants:?}"
        );
        assert!(values(PROBE_UNIT, "WantedBy").is_empty());
        assert_eq!(values(PROBE_UNIT, "ConditionPathExists"), vec!["!/"]);
        assert_eq!(values(PROBE_UNIT, "CapabilityBoundingSet"), vec![""]);
        assert_eq!(values(PROBE_UNIT, "AmbientCapabilities"), vec![""]);
    }

    #[test]
    fn test_filesystem_probe_refuses_before_reading_config_or_connecting() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("fixture"))?;
        let config = dir.path().join("absent.toml");
        let socket = dir.path().join("absent.sock");
        let cli = Cli::try_parse_from([
            std::ffi::OsStr::new("harw-probe-fs"),
            std::ffi::OsStr::new("--config"),
            config.as_os_str(),
            std::ffi::OsStr::new("--sentinel-socket"),
            socket.as_os_str(),
        ])
        .map_err(ctx("parse probe arguments"))?;
        assert!(matches!(
            super::run(cli, &socket),
            Err(super::ProbeError::FanotifySourceUnavailable)
        ));
        Ok(())
    }

    /// The disabled unit keeps a compatible command line for existing installations.
    #[test]
    fn test_probe_unit_reads_its_scope_from_the_config() -> TestResult {
        let exec = values(PROBE_UNIT, "ExecStart")
            .into_iter()
            .next()
            .ok_or(TestError::Missing("ExecStart"))?;
        assert!(!exec.contains("--scope-root"), "{exec}");
        assert!(!exec.contains("/srv/harw/watched"), "{exec}");
        let rendered = exec
            .replace("@LIBEXECDIR@/", "")
            .replace("@SYSCONFDIR@", "/etc/harw-dod");
        let cli =
            Cli::try_parse_from(rendered.split_whitespace()).map_err(ctx("unit ExecStart"))?;
        assert_eq!(
            cli.config,
            Some(std::path::PathBuf::from("/etc/harw-dod/config.toml"))
        );
        assert!(cli.scope_roots.is_empty() && cli.home_roots.is_empty());

        assert_eq!(values(PROBE_UNIT, "ProtectHome"), vec!["yes"]);
        Ok(())
    }
}

// Test-Fehlertyp (Bible R087/R165/R182), nur für Tests.
#[cfg(test)]
mod test_support;
