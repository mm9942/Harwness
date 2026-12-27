//! Experimental VM-only replacement for the retired fanotify collector.
//! Direct-child write-close events carry a path and time only. Never claim
//! recursive coverage, access to file contents, or process attribution.

mod reader;
mod roots;
mod sandbox;
#[cfg(test)]
#[path = "metadata/vm_tests.rs"]
mod vm;

use std::{
    io::{Read as _, Write as _},
    path::Path,
    time::Duration,
};

use harw_dod_signals::{EventKind, SecurityEvent};
use harw_types::SensorId;
use rustix::fs::inotify::{self, CreateFlags};

use crate::{cli::Cli, error::ProbeError, sink::metadata_sink};

const CMDLINE_LIMIT: usize = 4096;
const POLL_DELAY: Duration = Duration::from_millis(100);

fn permitted_boot(command: &str) -> bool {
    if command.is_empty() || command.len() > CMDLINE_LIMIT || command.contains('\0') {
        return false;
    }
    let required = [
        "harw_pr180_disposable=1",
        "harw_pr180_suite=fs",
        "harw_pr180_fs=1",
    ];
    required.into_iter().all(|required| {
        let Some((name, _)) = required.split_once('=') else {
            return false;
        };
        let mut values = command
            .split_ascii_whitespace()
            .filter(|item| item.split('=').next() == Some(name));
        values.next() == Some(required) && values.next().is_none()
    }) && !command.split_ascii_whitespace().any(|item| {
        matches!(
            item.split('=').next(),
            Some(
                "harw_pr180_installed"
                    | "harw_pr180_gateway"
                    | "harw_pr180_analysis"
                    | "harw_pr180_terminal"
            )
        )
    })
}

fn guarded_boot() -> std::io::Result<bool> {
    let mut command = String::new();
    std::fs::File::open("/proc/cmdline")?
        .take((CMDLINE_LIMIT + 1) as u64)
        .read_to_string(&mut command)?;
    Ok(permitted_boot(&command))
}

pub(super) fn run(cli: &Cli, socket: &Path) -> Result<(), ProbeError> {
    let unavailable = |_| ProbeError::MetadataUnavailable;
    if !cli.metadata_only || !guarded_boot().map_err(unavailable)? {
        return Err(ProbeError::MetadataUnavailable);
    }
    sandbox::unprivileged().map_err(unavailable)?;
    let paths = cli.metadata_roots()?;
    // The test route never impersonates a different installed sensor.
    if cli.sensor_id != "fsmon-0" {
        return Err(ProbeError::MetadataUnavailable);
    }
    let sensor =
        SensorId::try_from_str(&cli.sensor_id).map_err(|_| ProbeError::MetadataUnavailable)?;
    let sink = metadata_sink(socket).map_err(|_| ProbeError::MetadataUnavailable)?;
    let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)
        .map_err(|_| ProbeError::MetadataUnavailable)?;
    let roots = roots::Roots::attach(&fd, &paths).map_err(unavailable)?;
    sandbox::confine(&paths).map_err(unavailable)?;
    // A guest can create its synthetic write only after all guards are live.
    std::io::stdout()
        .lock()
        .write_all(b"harw-probe-fs: metadata-only VM watch armed\n")
        .map_err(unavailable)?;
    // Nothing from a partially armed group is published before confinement.
    loop {
        let Ok(events) = reader::poll(&fd, &roots, &sensor) else {
            let _ = sink.send(&SecurityEvent {
                sensor: sensor.clone(),
                observed_at: jiff::Timestamp::now(),
                actor: None,
                kind: EventKind::SensorDegraded {
                    sensor: sensor.clone(),
                },
            });
            return Err(ProbeError::MetadataUnavailable);
        };
        for event in events {
            sink.send(&event)
                .map_err(|_| ProbeError::MetadataUnavailable)?;
        }
        std::thread::sleep(POLL_DELAY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_dedicated_disposable_boot_can_opt_in() {
        let allowed = "quiet harw_pr180_suite=fs harw_pr180_disposable=1 harw_pr180_fs=1";
        assert!(permitted_boot(allowed));
        for change in [
            "harw_pr180_installed=1",
            "harw_pr180_fs=0",
            "harw_pr180_fs=1",
            "harw_pr180_suite=source",
            "harw_pr180_gateway=0",
        ] {
            assert!(!permitted_boot(&format!("{allowed} {change}")));
        }
        assert!(!permitted_boot(
            &allowed.replace("disposable=1", "disposable=0")
        ));
        assert!(!permitted_boot("harw_pr180_fs=1"));
        assert!(!permitted_boot(&format!(
            "{} {allowed}",
            "x".repeat(CMDLINE_LIMIT)
        )));
    }
}
