//! Detached process setup for local runtime workers.

use std::fs::File;
use std::io;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use crate::WorkId;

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
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--home")
        .arg(home)
        .arg("--profile")
        .arg(profile)
        .arg("__local-work-driver")
        .arg(work_id.as_str())
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
    detach_command(&mut command);
    command.spawn()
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
