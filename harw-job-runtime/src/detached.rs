//! Detached process setup for local runtime workers.

use std::fs::File;
use std::io;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use crate::WorkId;
use harw_types::ContentDigest;

mod team;
pub use team::{TeamEntry, TeamWorker};

/// Starts the current executable in its private local WorkDriver entry point
/// for one admitted job. The caller checks admission and the workspace binding
/// before calling this function.
///
/// # Errors
/// Returns an error if the current executable cannot be resolved or started.
pub fn spawn_local_work_driver(
    home: &Path,
    profile: &str,
    cwd: &Path,
    work_id: &WorkId,
    log: File,
) -> io::Result<Child> {
    local_worker(home, profile, cwd, work_id, "__local-work-driver")?
        .stderr(Stdio::from(log))
        .spawn()
}

/// The child consumes this single-use launch credential before claiming work.
pub const LOCAL_CYCLE_TICKET: &str = "HARW_LOCAL_CYCLE_LAUNCH_TICKET";

/// Run the current binary's ticketed Intent Cycle entry point. The application
/// must verify the ticket against the original durable job before claiming it.
///
/// # Errors
/// Returns an error when the current executable cannot be resolved or started.
pub fn spawn_local_intent_cycle(
    home: &Path,
    profile: &str,
    cwd: &Path,
    work_id: &WorkId,
    ticket: ContentDigest,
) -> io::Result<Child> {
    cycle_command(home, profile, cwd, work_id, ticket)?.spawn()
}

fn cycle_command(
    home: &Path,
    profile: &str,
    cwd: &Path,
    work_id: &WorkId,
    ticket: ContentDigest,
) -> io::Result<Command> {
    let mut command = local_worker(home, profile, cwd, work_id, "__local-intent-cycle")?;
    command.env(LOCAL_CYCLE_TICKET, ticket.to_string());
    Ok(command)
}

fn local_worker(
    home: &Path,
    profile: &str,
    cwd: &Path,
    work_id: &WorkId,
    entry: &'static str,
) -> io::Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--home")
        .arg(home)
        .arg("--profile")
        .arg(profile)
        .arg(entry)
        .arg(work_id.as_str())
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove(LOCAL_CYCLE_TICKET);
    detach_command(&mut command);
    Ok(command)
}

/// Configures the child to use a separate process group on Unix. Other
/// platforms use their equivalent process flags when available.
pub fn detach_command(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(not(any(unix, windows)))]
    let _ = command;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_process_command_has_only_work_id_and_no_ticket_in_argv() -> io::Result<()> {
        let ticket = ContentDigest::of(b"synthetic one-use ticket");
        let work = WorkId::from_str("exact-work");
        let command = cycle_command(
            Path::new("/owner-home"),
            "owner",
            Path::new("/workspace"),
            &work,
            ticket,
        )?;
        assert_eq!(command.get_current_dir(), Some(Path::new("/workspace")));
        let arguments: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .collect();
        assert_eq!(
            arguments,
            [
                "--home",
                "/owner-home",
                "--profile",
                "owner",
                "__local-intent-cycle",
                "exact-work"
            ]
        );
        assert!(command.get_envs().any(|(key, value)| {
            key == LOCAL_CYCLE_TICKET
                && value.is_some_and(|value| value == ticket.to_string().as_str())
        }));
        Ok(())
    }
}
