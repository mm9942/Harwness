//! Evidence for the per-service readiness table of `harw dod doctor`
//! ([`ServiceReport`]).
//!
//! Unit states and guard files are read by any user. An owner service is
//! asked only by root and an isolated launcher only by its gateway account,
//! which root is not. Both are asked only while the unit is active and the
//! configuration is confirmed, and only through the existing side-effect-free
//! readiness exchange. For everyone else the answer stays unknown, never no.
//! Every detail is a fixed text or a count: nothing from a configuration file
//! or a peer reaches the report.

use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use harw_dod_client::{
    DodClientContext, DodStatus, FilePresence, OwnerServiceInputs, SERVICE_UNITS, ServiceInputs,
    ServiceProbe, ServiceReport, StageFact, StageState, UnitState, unit_states_for,
};
use harw_ops::dod::HEALTH_MAX_AGE;

/// The gateway's client configuration of the DoD owner.
const DOD_OWNER_CLIENT: &str = "/etc/harw-owner-profile/dod-owner-client.json";
/// Startup file of the terminal launcher.
const TERMINAL_LAUNCHER: &str = "/etc/harw-owner-profile/terminal-launcher.json";
/// Startup file of the gateway's side of the terminal.
const TERMINAL_GATEWAY: &str = "/etc/harw-owner-profile/terminal-gateway.json";
/// Startup file of the command launcher.
const COMMANDS_LAUNCHER: &str = "/etc/harw-owner-profile/commands-launcher.json";
/// Startup file of the gateway's side of the commands.
const COMMANDS_GATEWAY: &str = "/etc/harw-owner-profile/commands-gateway.json";
/// Startup file of the isolated terminal launcher.
const ISOLATED_TERMINAL_LAUNCHER: &str = "/etc/harw-isolated-launchers/terminal-launcher.json";
/// Startup file of the gateway's side of the isolated terminal.
const ISOLATED_TERMINAL_GATEWAY: &str = "/etc/harw-isolated-launchers/terminal-gateway.json";
/// Startup file of the isolated command launcher.
const ISOLATED_COMMANDS_LAUNCHER: &str = "/etc/harw-isolated-launchers/commands-launcher.json";
/// Startup file of the gateway's side of the isolated commands.
const ISOLATED_COMMANDS_GATEWAY: &str = "/etc/harw-isolated-launchers/commands-gateway.json";
/// State directory of the isolated terminal's gateway side. Its owner is the
/// gateway account.
const ISOLATED_TERMINAL_STATE: &str = "/var/lib/harw-isolated-launchers/terminal-gateway";
/// State directory of the isolated commands' gateway side.
const ISOLATED_COMMANDS_STATE: &str = "/var/lib/harw-isolated-launchers/commands-gateway";

/// Collects the report of the running host.
pub(super) fn collect(client: &DodClientContext, status: &DodStatus) -> ServiceReport {
    // An empty list is reported as unknown, never as absent.
    let units = unit_states_for(&SERVICE_UNITS, client.search_path.as_deref()).unwrap_or_default();
    let dod_owner = owner_inputs(
        &units,
        "harw-dod-owner.service",
        &[DOD_OWNER_CLIENT],
        dod_owner_probe,
    );
    let owner_terminal = owner_inputs(
        &units,
        "harw-owner-terminal.service",
        &[TERMINAL_LAUNCHER, TERMINAL_GATEWAY],
        || terminal_probe(TERMINAL_GATEWAY),
    );
    let owner_commands = owner_inputs(
        &units,
        "harw-owner-commands.service",
        &[COMMANDS_LAUNCHER, COMMANDS_GATEWAY],
        || commands_probe(COMMANDS_GATEWAY),
    );
    let isolated_terminal = isolated_inputs(
        &units,
        "harw-isolated-terminal.service",
        &[ISOLATED_TERMINAL_LAUNCHER, ISOLATED_TERMINAL_GATEWAY],
        Path::new(ISOLATED_TERMINAL_STATE),
        || terminal_probe(ISOLATED_TERMINAL_GATEWAY),
    );
    let isolated_commands = isolated_inputs(
        &units,
        "harw-isolated-commands.service",
        &[ISOLATED_COMMANDS_LAUNCHER, ISOLATED_COMMANDS_GATEWAY],
        Path::new(ISOLATED_COMMANDS_STATE),
        || commands_probe(ISOLATED_COMMANDS_GATEWAY),
    );
    ServiceReport::build(&ServiceInputs {
        status,
        units: &units,
        now: client.now,
        health_max_age: HEALTH_MAX_AGE,
        escalator_flag: FilePresence::of(&client.warden_flag.with_file_name("escalator.enable")),
        warden_flag: FilePresence::of(&client.warden_flag),
        dod_owner,
        owner_terminal,
        owner_commands,
        isolated_terminal,
        isolated_commands,
    })
}

/// The evidence about one owner service; `ask` runs only when allowed.
fn owner_inputs(
    units: &[UnitState],
    unit: &str,
    files: &[&str],
    ask: impl FnOnce() -> ServiceProbe,
) -> OwnerServiceInputs {
    let configured = configured(files);
    let probe = if rustix::process::geteuid().as_raw() != 0 {
        ServiceProbe::not_asked("asking the service needs root")
    } else {
        ask_running(units, unit, &configured, ask)
    };
    OwnerServiceInputs { configured, probe }
}

/// The evidence about one isolated launcher. It answers only the account that
/// owns `gateway_state`, so nobody else, root included, runs `ask`.
fn isolated_inputs(
    units: &[UnitState],
    unit: &str,
    files: &[&str],
    gateway_state: &Path,
    ask: impl FnOnce() -> ServiceProbe,
) -> OwnerServiceInputs {
    let configured = configured(files);
    let probe = if is_gateway_account(gateway_state) {
        ask_running(units, unit, &configured, ask)
    } else {
        ServiceProbe::not_asked("asking the service needs its gateway account")
    };
    OwnerServiceInputs { configured, probe }
}

/// Runs `ask` only while `unit` is active and its configuration is confirmed.
fn ask_running(
    units: &[UnitState],
    unit: &str,
    configured: &StageFact,
    ask: impl FnOnce() -> ServiceProbe,
) -> ServiceProbe {
    let active = units
        .iter()
        .any(|state| state.unit == unit && state.is_active());
    if !active {
        ServiceProbe::not_asked("unit not active")
    } else if configured.state != StageState::Yes {
        ServiceProbe::not_asked("configuration not confirmed")
    } else {
        ask()
    }
}

/// Whether this process runs as the nonroot owner of the gateway's
/// `state_dir`.
fn is_gateway_account(state_dir: &Path) -> bool {
    let euid = rustix::process::geteuid().as_raw();
    euid != 0
        && std::fs::symlink_metadata(state_dir)
            .is_ok_and(|meta| meta.is_dir() && meta.uid() == euid)
}

/// Whether all `files` are there. Their contents are never read.
fn configured(files: &[&str]) -> StageFact {
    let found: Vec<FilePresence> = files
        .iter()
        .map(|file| FilePresence::of(Path::new(file)))
        .collect();
    if found.iter().all(|file| *file == FilePresence::Present) {
        StageFact::new(StageState::Yes, "configuration files present")
    } else if found.contains(&FilePresence::Absent) {
        StageFact::new(StageState::No, "configuration file missing")
    } else {
        StageFact::new(StageState::Unknown, "configuration cannot be checked")
    }
}

/// Connects to the DoD owner and drops the handle at once: no snapshot is
/// requested and nothing is answered.
#[cfg(target_os = "linux")]
fn dod_owner_probe() -> ServiceProbe {
    use std::io::ErrorKind;

    use harw_runtime::dod_watch::DodOwnerHandle;

    match DodOwnerHandle::connect(Path::new(DOD_OWNER_CLIENT)).map(drop) {
        Ok(()) => ServiceProbe {
            ready: StageFact::new(StageState::Yes, "protocol handshake answered"),
            admitted: StageFact::new(StageState::Yes, "root gateway account accepted"),
        },
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound
                    | ErrorKind::ConnectionRefused
                    | ErrorKind::TimedOut
                    | ErrorKind::WouldBlock
            ) =>
        {
            ServiceProbe {
                ready: StageFact::new(StageState::No, "the owner does not answer"),
                admitted: StageFact::new(StageState::Unknown, "the owner does not answer"),
            }
        }
        Err(_) => ServiceProbe::not_asked("the owner handshake failed"),
    }
}

#[cfg(not(target_os = "linux"))]
fn dod_owner_probe() -> ServiceProbe {
    ServiceProbe::not_asked("this build cannot ask the launcher")
}

#[cfg(all(target_os = "linux", feature = "onion-terminal"))]
fn terminal_probe(gateway: &str) -> ServiceProbe {
    match harw_terminal::TerminalService::inspect(Path::new(gateway)) {
        Ok(found) => launcher_probe(found.profiles, found.ready_profiles, found.granted_profiles),
        Err(_) => ServiceProbe::not_asked("gateway configuration refused"),
    }
}

#[cfg(not(all(target_os = "linux", feature = "onion-terminal")))]
fn terminal_probe(_gateway: &str) -> ServiceProbe {
    ServiceProbe::not_asked("this build cannot ask the launcher")
}

#[cfg(all(target_os = "linux", feature = "onion-operator-command"))]
fn commands_probe(gateway: &str) -> ServiceProbe {
    use harw_terminal::operator_command::OperatorCommandService;

    match OperatorCommandService::inspect(Path::new(gateway)) {
        Ok(found) => launcher_probe(found.profiles, found.ready_profiles, found.granted_profiles),
        Err(_) => ServiceProbe::not_asked("gateway configuration refused"),
    }
}

#[cfg(not(all(target_os = "linux", feature = "onion-operator-command")))]
fn commands_probe(_gateway: &str) -> ServiceProbe {
    ServiceProbe::not_asked("this build cannot ask the launcher")
}

/// The answer of a launcher inspection: `ready` of `profiles` answer, and
/// `granted` of them hold a current device grant (`None`: unknown).
#[cfg(any(
    test,
    all(
        target_os = "linux",
        any(feature = "onion-terminal", feature = "onion-operator-command")
    )
))]
fn launcher_probe(profiles: usize, ready: usize, granted: Option<usize>) -> ServiceProbe {
    let answering = if profiles > 0 && ready == profiles {
        StageState::Yes
    } else {
        StageState::No
    };
    let admitted = match granted {
        Some(0) => StageFact::new(StageState::No, "no current device grant"),
        Some(count) => StageFact::new(
            StageState::Yes,
            format!(
                "{count} profiles with a current grant; device enrollment is checked per connection"
            ),
        ),
        None => StageFact::new(StageState::Unknown, "device grants cannot be read"),
    };
    ServiceProbe {
        ready: StageFact::new(answering, format!("{ready} of {profiles} profiles answer")),
        admitted,
    }
}

#[cfg(test)]
mod tests {
    use time::OffsetDateTime;

    use super::*;

    #[test]
    fn launcher_probe_keeps_ready_and_admitted_apart() {
        use StageState::{No, Unknown, Yes};
        for (profiles, ready, granted, expected) in [
            (1, 0, Some(1), (No, Yes)),
            (1, 1, Some(0), (Yes, No)),
            (1, 1, Some(1), (Yes, Yes)),
            (1, 1, None, (Yes, Unknown)),
            (0, 0, Some(0), (No, No)),
            (0, 0, None, (No, Unknown)),
        ] {
            let probe = launcher_probe(profiles, ready, granted);
            assert_eq!(
                (probe.ready.state, probe.admitted.state),
                expected,
                "{profiles} {ready} {granted:?}"
            );
        }
        assert_eq!(
            launcher_probe(1, 0, None).ready.detail,
            "0 of 1 profiles answer"
        );
    }

    #[test]
    fn only_the_nonroot_state_owner_is_the_gateway_account() -> Result<(), std::io::Error> {
        let dir = tempfile::tempdir()?;
        let root = rustix::process::geteuid().as_raw() == 0;
        assert_eq!(is_gateway_account(dir.path()), !root);
        assert!(!is_gateway_account(&dir.path().join("missing")));
        let file = dir.path().join("file");
        std::fs::write(&file, "")?;
        assert!(!is_gateway_account(&file));
        Ok(())
    }

    /// Without `systemctl` nothing runs or is ready as far as the report can
    /// tell, and no service is asked (no unit counts as active). The
    /// configuration stage depends on the test host and is not asserted.
    #[test]
    fn collect_without_systemctl_reports_unknown() -> Result<(), std::io::Error> {
        let dir = tempfile::tempdir()?;
        let mut client = DodClientContext::new(dir.path().join("home"), OffsetDateTime::UNIX_EPOCH);
        client.system_export_dir = dir.path().join("system-export");
        client.export_dir = Some(dir.path().join("export"));
        client.config_path = Some(dir.path().join("etc").join("config.toml"));
        client.libexec_dir = dir.path().join("libexec");
        client.warden_flag = dir.path().join("etc").join("warden.enable");
        client.search_path = None;
        let report = collect(&client, &harw_dod_client::status(&client));
        assert_eq!(report.services.len(), 11);
        for row in &report.services {
            assert_eq!(row.running.state, StageState::Unknown, "{}", row.service);
            assert_eq!(row.ready.state, StageState::Unknown, "{}", row.service);
        }
        Ok(())
    }
}
