//! Kernel-confirmed execution of a prepared terminal child.

use std::io;
use std::os::fd::{AsFd as _, OwnedFd};
use std::time::{Duration, Instant};

use harw_job_linux::LinuxProcess;
use nix::sys::{ptrace, signal};
use nix::unistd::Pid;
use rustix::process::{WaitId, WaitIdOptions, waitid};

use crate::ExecError;

fn refused(error: impl std::fmt::Display) -> ExecError {
    ExecError::Sandbox {
        message: error.to_string(),
    }
}

pub(crate) fn trace_me(supervisor: u32) -> Result<(), ExecError> {
    // Cover the interval before the supervisor can install PTRACE_O_EXITKILL.
    rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL))
        .map_err(refused)?;
    if rustix::process::getppid().map(|pid| pid.as_raw_pid() as u32) != Some(supervisor) {
        return Err(refused("terminal supervisor disappeared before tracing"));
    }
    ptrace::traceme().map_err(refused)
}

pub(crate) fn stop_before_exec() -> Result<(), ExecError> {
    signal::raise(signal::Signal::SIGSTOP).map_err(refused)
}

/// A stopped terminal image supervised by the thread that spawned it.
/// Waits use the pidfd. `ptrace` operations also require the kernel's exact
/// tracee relationship and cannot address a recycled process ID.
pub struct TerminalTrace {
    pid: Pid,
    process: OwnedFd,
}

impl TerminalTrace {
    pub fn wait_prepared(child: &LinuxProcess, timeout: Duration) -> io::Result<Self> {
        let pid = i32::try_from(child.pid()).map_err(io::Error::other)?;
        let trace = Self {
            pid: Pid::from_raw(pid),
            process: child.readiness_fd().map_err(io::Error::other)?,
        };
        trace.wait_trap(libc::SIGSTOP, timeout)?;
        ptrace::setoptions(
            trace.pid,
            ptrace::Options::PTRACE_O_TRACEEXEC | ptrace::Options::PTRACE_O_EXITKILL,
        )?;
        Ok(trace)
    }

    /// Let the trusted trampoline attempt exec and await the kernel's exec
    /// event. The configured image is still stopped at this point.
    pub fn confirm_exec(&self, timeout: Duration) -> io::Result<()> {
        ptrace::cont(self.pid, None)?;
        self.wait_trap(libc::SIGTRAP | (libc::PTRACE_EVENT_EXEC << 8), timeout)
    }

    /// This is the only transition allowing the new image to run.
    pub fn release(self) -> io::Result<()> {
        ptrace::detach(self.pid, None)?;
        Ok(())
    }

    fn wait_trap(&self, expected: i32, timeout: Duration) -> io::Result<()> {
        let end = Instant::now() + timeout;
        loop {
            // EXITED alone would reap the child. Leave it to LinuxProcess.
            match waitid(
                WaitId::PidFd(self.process.as_fd()),
                WaitIdOptions::STOPPED | WaitIdOptions::NOHANG,
            ) {
                Ok(Some(status)) if status.trapping_signal() == Some(expected) => return Ok(()),
                Ok(Some(_)) => return Err(io::Error::other("unexpected terminal trampoline stop")),
                Ok(None) | Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
            if waitid(
                WaitId::PidFd(self.process.as_fd()),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            )?
            .is_some()
            {
                return Err(io::Error::other(
                    "terminal trampoline exited before the expected stop",
                ));
            }
            if Instant::now() >= end {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "terminal trampoline did not reach expected stop",
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
