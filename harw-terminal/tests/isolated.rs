//! Non-root broker half of the disposable Linux process fixture. The guest
//! supervisor owns publication of grants and witnesses each cgroup separately.

#![cfg(all(target_os = "linux", feature = "operator-command"))]

use harw_terminal::TerminalIdentity;
use harw_types::{DeviceId, NodeId, TenantId};
use std::io::{self, Write as _};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[path = "isolated/command.rs"]
mod command;
#[path = "isolated/terminal.rs"]
mod terminal;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn identity() -> TestResult<TerminalIdentity> {
    Ok(TerminalIdentity {
        tenant: TenantId::try_from_str("fixture")?,
        device: DeviceId::try_from_str("desktop")?,
        peer_node: NodeId::try_from_str("enrolled-desktop")?,
        key_fingerprint: [17; 32],
        node: NodeId::try_from_str("gateway")?,
    })
}

fn eventually<T>(mut observe: impl FnMut() -> TestResult<Option<T>>) -> TestResult<T> {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if let Some(value) = observe()? {
            return Ok(value);
        }
        if Instant::now() >= deadline {
            return Err("isolated broker observation timed out".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn barrier(event: &str) -> TestResult {
    let mut out = io::stdout().lock();
    writeln!(out, "\nHARW_TERMINAL_BARRIER {event}")?;
    out.flush()?;
    drop(out);
    let mut reply = String::new();
    io::stdin().read_line(&mut reply)?;
    if reply != "continue\n" {
        return Err("guest supervisor disconnected".into());
    }
    Ok(())
}

#[test]
#[ignore = "only via isolated_vm.py in the dedicated disposable terminal guest"]
fn guest_broker() -> TestResult {
    assert_eq!(rustix::process::getuid().as_raw(), 2003);
    assert_eq!(rustix::process::geteuid().as_raw(), 2003);
    let boot = std::fs::read_to_string("/proc/cmdline")?;
    for token in [
        "harw_pr180_disposable=1",
        "harw_pr180_suite=terminal",
        "harw_pr180_terminal=1",
    ] {
        assert!(boot.split_whitespace().any(|field| field == token));
    }
    let step = std::env::var("HARW_ISOLATED_STEP")?;
    let root = Path::new("/run/harw-isolated");
    match step.as_str() {
        "terminal-grants" | "terminal-live" | "terminal-reopen" | "terminal-launcher" => {
            terminal::exercise(&root.join("terminal/gateway.json"), &step)
        }
        "command-live" | "command-reopen" | "command-unknown" | "command-offline" => {
            command::exercise(&root.join("command/gateway.json"), &step)
        }
        _ => Err("unexpected isolated broker phase".into()),
    }
}
