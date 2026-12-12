//! Fixed-profile launcher. Run under the provisioned, unprivileged shell UID.

mod cgroup;
mod leases;
#[cfg(feature = "operator-command")]
pub mod operator_command;
mod workspace;

use std::fs::Permissions;
use std::io::{self, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use harw_job_core::{EnforcementState, ExitOutcome};
use harw_job_exec::{CgroupJoin, ExecPlanV1, TerminalSetup, TerminalTrace, TrampolineCommand};
use harw_job_linux::{
    LinuxProcess, ProcessError, RlimitResource, RlimitSet, RlimitValue, SignalKind,
};
use harw_protocol::terminal::TerminalSize;
use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::pty::{OpenptFlags, ioctl_tiocgptpeer, openpt, unlockpt};
use rustix::termios::{Winsize, tcgetwinsize, tcsetwinsize};
use serde::Deserialize;

use crate::{local, state};
use cgroup::{Cgroups, OwnedCgroup};
use leases::Leases;

const MAX_WORKERS: usize = 12;
#[cfg(feature = "operator-command")]
const CLEANUP_RETRY: Duration = Duration::from_millis(250);
const MAX_LIFETIME: Duration = Duration::from_secs(8 * 60 * 60);

/// Private launch configuration. Loaded only from a root-owned startup file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    uid: u32,
    gateway_uid: u32,
    account: String,
    program: PathBuf,
    args: Vec<String>,
    probe_args: Vec<String>,
    workspace: PathBuf,
    cgroup_root: PathBuf,
    state_dir: PathBuf,
    socket: PathBuf,
    trampoline: PathBuf,
}

impl Config {
    fn read(path: &Path) -> io::Result<Self> {
        let mut bytes = Vec::new();
        state::root_file(path)?.take(8193).read_to_end(&mut bytes)?;
        if bytes.len() > 8192 {
            return Err(io::Error::other("terminal launcher config too large"));
        }
        let config: Self = serde_json::from_slice(&bytes)?;
        let caller = rustix::process::geteuid().as_raw();
        let workspace = config.workspace.metadata()?;
        if config.uid == 0
            || config.uid != caller
            || rustix::process::getuid().as_raw() != caller
            || config.gateway_uid == 0
            || config.gateway_uid == caller
            || !state::valid_profile(&config.account)
            || !valid_args(&config.args)
            || config.probe_args.is_empty()
            || !valid_args(&config.probe_args)
            || config.workspace.canonicalize()? != config.workspace
            || !workspace.is_dir()
            || workspace.uid() != caller
            || workspace.mode() & 0o077 != 0
            || !config.socket.is_absolute()
            || config.state_dir.starts_with(&config.workspace)
            || config.socket.starts_with(&config.workspace)
            || config.workspace.starts_with(&config.state_dir)
            || ["/usr", "/bin", "/lib", "/lib64"]
                .iter()
                .any(|root| config.state_dir.starts_with(root) || config.socket.starts_with(root))
        {
            return Err(io::Error::other("invalid terminal launcher profile"));
        }
        for executable in [&config.program, &config.trampoline] {
            let mode = state::root_file(executable)?.metadata()?.mode();
            if mode & 0o111 == 0 || mode & 0o6000 != 0 {
                return Err(io::Error::other(
                    "terminal launch binaries must be ordinary executables",
                ));
            }
        }
        Ok(config)
    }
}

struct Launcher {
    config: Config,
    cgroups: Cgroups,
    authority: local::LauncherIdentity,
    healthy: AtomicBool,
    sessions: AtomicUsize,
    leases: std::sync::Mutex<Leases>,
}

/// Serve the one fixed profile defined in the root-owned configuration file.
/// The OS service manager must run this binary under that profile's account.
pub fn serve(config: &Path) -> io::Result<()> {
    let config = Config::read(config)?;
    rustix::thread::set_no_new_privs(true)?;
    if harw_job_linux::capabilities::drop_capabilities(&[], true).map_err(other)?
        != EnforcementState::Enforced
    {
        return Err(io::Error::other(
            "terminal launcher capabilities were not dropped",
        ));
    }
    let cgroups = Cgroups::open(
        &config.cgroup_root,
        &config.workspace,
        config.state_dir.clone(),
    )?;
    let launcher = Arc::new(Launcher {
        authority: cgroups.authority()?,
        config,
        cgroups,
        healthy: AtomicBool::new(true),
        sessions: AtomicUsize::new(0),
        leases: std::sync::Mutex::new(Leases::new()),
    });
    launcher.probe()?;
    let socket = &launcher.config.socket;
    if socket
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_socket() && meta.uid() == launcher.config.uid)
    {
        std::fs::remove_file(socket)?;
    }
    let listener = UnixListener::bind(socket)?;
    std::fs::set_permissions(socket, Permissions::from_mode(0o660))?;
    for incoming in listener.incoming() {
        let stream = incoming?;
        if local::peer_uid(&stream).ok() != Some(launcher.config.gateway_uid) {
            continue;
        }
        if launcher.sessions.fetch_add(1, Ordering::AcqRel) >= MAX_WORKERS {
            launcher.sessions.fetch_sub(1, Ordering::AcqRel);
            continue;
        }
        let current = Arc::clone(&launcher);
        if std::thread::Builder::new()
            .name("harw-terminal-lease".into())
            .spawn(move || {
                let _slot = Slot(&current.sessions);
                if current.handle(&stream).is_err() {
                    let _ = (&stream).write_all(&[local::FAILED]);
                }
            })
            .is_err()
        {
            launcher.sessions.fetch_sub(1, Ordering::AcqRel);
        }
    }
    Err(io::Error::other("terminal launcher listener ended"))
}

struct Slot<'a>(&'a AtomicUsize);
impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Launcher {
    fn probe(&self) -> io::Result<()> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let (mut process, trace, _master) = self.prepare(
            &id,
            TerminalSize { rows: 24, cols: 80 },
            &self.config.probe_args,
        )?;
        trace.confirm_exec(Duration::from_secs(1))?;
        trace.release()?;
        let passed = process
            .child()?
            .wait_timeout(Duration::from_secs(1))
            .map_err(other)?
            == Some(ExitOutcome::Exited(0));
        process.finish()?;
        if !passed {
            return Err(io::Error::other(
                "configured terminal program failed its sandbox startup probe",
            ));
        }
        Ok(())
    }

    fn handle(&self, mut socket: &UnixStream) -> io::Result<()> {
        socket.set_read_timeout(Some(local::OPEN_TIMEOUT))?;
        socket.set_write_timeout(Some(local::OPEN_TIMEOUT))?;
        let mut opcode = [0];
        socket.read_exact(&mut opcode)?;
        if opcode == [local::PROBE] {
            if !self.healthy.load(Ordering::Acquire) {
                return Err(io::Error::other("terminal launcher unhealthy"));
            }
            socket.write_all(&[local::READY])?;
            return socket.write_all(&self.authority);
        }
        let mut authority = [0; 32];
        socket.read_exact(&mut authority)?;
        if authority != self.authority {
            return Err(io::Error::other("terminal launcher custody changed"));
        }
        if opcode == [local::RECOVER] {
            let mut id = [0; 32];
            socket.read_exact(&mut id)?;
            let id = std::str::from_utf8(&id).map_err(other)?;
            if !state::valid_id(id) {
                return Err(io::Error::other("invalid terminal lease"));
            }
            let active = self.leases.lock().map_err(other)?.cancel_active(id);
            let cleaned = !active && self.cgroups.retry_cleanup(id)?;
            return socket.write_all(&[if cleaned { local::READY } else { local::FAILED }]);
        }
        if opcode != [local::PREPARE] {
            return Err(io::Error::other("invalid terminal launcher request"));
        }
        if !self.healthy.load(Ordering::Acquire) {
            return Err(io::Error::other("terminal launcher unhealthy"));
        }
        let mut dimensions = [0; 4];
        socket.read_exact(&mut dimensions)?;
        let size = TerminalSize {
            rows: u16::from_be_bytes([dimensions[0], dimensions[1]]),
            cols: u16::from_be_bytes([dimensions[2], dimensions[3]]),
        }
        .validate()
        .map_err(other)?;
        let id = self.leases.lock().map_err(other)?.prepare(socket)?;
        let result = self.run_lease(socket, &id, size);
        let mut leases = self.leases.lock().map_err(other)?;
        if !self.cgroups.cleaned(&id) {
            self.healthy.store(false, Ordering::Release);
            tracing::error!(
                terminal_id = id,
                "terminal launcher requires exact cgroup recovery"
            );
        }
        leases.retire(&id);
        result
    }

    fn run_lease(&self, mut socket: &UnixStream, id: &str, size: TerminalSize) -> io::Result<()> {
        if !self.cgroups.cleaned(id) {
            return Err(io::Error::other("terminal lease id already owned"));
        }
        let (mut process, trace, master) = self.prepare(id, size, &self.config.args)?;
        let readiness = process.child()?.readiness_fd().map_err(other)?;
        local::send_prepared(socket, id)?;
        let mut decision = [0];
        socket.read_exact(&mut decision)?;
        if decision == [local::CANCEL] {
            process.finish()?;
            return Ok(());
        }
        if decision != [local::COMMIT] || socket_cancelled_before_release(socket)? {
            return Err(io::Error::other("terminal lease was not committed"));
        }
        self.leases.lock().map_err(other)?.commit(id)?;
        trace.confirm_exec(Duration::from_secs(1))?;
        if socket_cancelled_before_release(socket)? {
            return Err(io::Error::other(
                "terminal lease disconnected before exec release",
            ));
        }
        local::send_pty(socket, &master)?;
        self.leases.lock().map_err(other)?.release(id, || {
            if socket_cancelled_before_release(socket)? {
                return Err(io::Error::other(
                    "terminal socket cancelled before exec release",
                ));
            }
            trace.release()
        })?;
        socket.write_all(&[local::STARTED])?;
        let mut descriptors = [
            PollFd::new(socket, PollFlags::IN),
            PollFd::new(&readiness, PollFlags::IN),
        ];
        let timeout = MAX_LIFETIME.try_into().map_err(other)?;
        loop {
            match poll(&mut descriptors, Some(&timeout)) {
                Err(rustix::io::Errno::INTR) => continue,
                answer => {
                    answer?;
                    break;
                }
            }
        }
        // Only the verified peer holds the lease socket. Any input, hangup or
        // timeout ends the lease, and child exit also removes all descendants.
        let outcome = process.finish()?;
        local::send_outcome(socket, outcome)
    }

    fn prepare(
        &self,
        id: &str,
        size: TerminalSize,
        args: &[String],
    ) -> io::Result<(Process<'_>, TerminalTrace, OwnedFd)> {
        let group = self.cgroups.create(id)?;
        let (master, slave) = open_pty(size)?;
        let (mut plan, setup) = contained_plan(
            &self.cgroups, &group, self.config.uid, &self.config.program,
            shell_arguments(&self.config.program, args),
        )?;
        plan.terminal = Some(setup.clone());
        let (process, trace) = spawn_contained(
            group, &self.cgroups, &self.config.trampoline, &self.config.account,
            &plan, &setup.workspace,
            |command| {
                command.env("TERM", "xterm-256color")
                    .stdin(Stdio::from(slave.try_clone()?))
                    .stdout(Stdio::from(slave.try_clone()?))
                    .stderr(Stdio::from(slave));
                Ok(())
            },
        )?;
        Ok((process, trace, master))
    }
}

fn contained_plan(
    cgroups: &Cgroups,
    group: &OwnedCgroup<'_>,
    uid: u32,
    program: &Path,
    args: Vec<String>,
) -> io::Result<(ExecPlanV1, TerminalSetup)> {
    let mut limits = RlimitSet::new();
    limits.set(RlimitResource::Core, RlimitValue::fixed(0));
    limits.set(RlimitResource::Nofile, RlimitValue::fixed(256));
    limits.set(RlimitResource::FileSize, RlimitValue::fixed(256 * 1024 * 1024));
    let plan = ExecPlanV1::new(program)
        .with_args(args)
        .with_rlimits(limits)
        .with_cgroup(CgroupJoin {
            root: cgroups.root().into(),
            relative: group.name.clone(),
            limits: Some(EnforcementState::Enforced),
        });
    let setup = TerminalSetup {
        uid,
        supervisor_pid: std::process::id(),
        cgroup: group.placement.clone(),
        workspace: group.workspace()?,
        workspace_identity: group.workspace_identity()?,
    };
    Ok((plan, setup))
}

fn spawn_contained<'a>(
    mut group: OwnedCgroup<'a>,
    cgroups: &Cgroups,
    trampoline: &Path,
    account: &str,
    plan: &ExecPlanV1,
    workspace: &Path,
    configure: impl FnOnce(&mut std::process::Command) -> io::Result<()>,
) -> io::Result<(Process<'a>, TerminalTrace)> {
    let mut launch = TrampolineCommand::new(trampoline, plan, &cgroups.state_dir()).map_err(other)?;
    let result = (|| {
        let command = launch.command_mut();
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env("HOME", workspace)
            .env("TMPDIR", workspace)
            .env("HISTFILE", "/dev/null")
            .env("HISTSIZE", "0")
            .env("HISTFILESIZE", "0")
            .env("USER", account)
            .env("LOGNAME", account)
            .current_dir(workspace);
        configure(command)?;
        group.arm_child()?;
        let (child, _) = match LinuxProcess::spawn(command) {
            Ok(child) => child,
            Err(error) => {
                if matches!(&error, ProcessError::Spawn(_)) {
                    group.confirm_child_reaped()?;
                }
                return Err(other(error));
            }
        };
        let mut process = Process {
            child: Some(child),
            group,
            finished: false,
        };
        let trace = TerminalTrace::wait_prepared(process.child()?, Duration::from_secs(1))?;
        let fully_enforced = launch.read_report().map_err(other)?.is_some_and(|report| {
            [report.filesystem, report.resource_limits, report.no_new_privs, report.capabilities, report.network]
                .iter().all(|state| *state == EnforcementState::Enforced)
        });
        if !fully_enforced {
            return Err(io::Error::other("launch trampoline did not prove setup"));
        }
        Ok((process, trace))
    })();
    launch.discard_plan();
    launch.remove_report();
    result
}

fn valid_args(args: &[String]) -> bool {
    args.len() <= 8
        && args
            .iter()
            .all(|arg| arg.len() <= 256 && !arg.contains('\0'))
}

fn shell_arguments(program: &Path, args: &[String]) -> Vec<String> {
    let mut configured = Vec::new();
    if program.file_name().is_some_and(|name| name == "bash") {
        configured.extend(["--noprofile".into(), "--norc".into()]);
    }
    configured.extend(args.iter().cloned());
    configured
}

fn socket_cancelled_before_release(socket: &UnixStream) -> io::Result<bool> {
    let mut fds = [PollFd::new(socket, PollFlags::IN | PollFlags::RDHUP)];
    poll(&mut fds, Some(&rustix::event::Timespec::default()))?;
    Ok(fds[0].revents().intersects(
        PollFlags::IN | PollFlags::RDHUP | PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL,
    ))
}

struct Process<'a> {
    child: Option<LinuxProcess>,
    group: OwnedCgroup<'a>,
    finished: bool,
}

impl Process<'_> {
    fn child(&mut self) -> io::Result<&mut LinuxProcess> {
        self.child
            .as_mut()
            .ok_or_else(|| io::Error::other("terminal child custody unavailable"))
    }

    fn finish(&mut self) -> io::Result<ExitOutcome> {
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| io::Error::other("terminal child custody unavailable"))?;
        // The exact pidfd also covers a trampoline blocked before entering its cgroup.
        let already_reaped = child.try_status().map_err(other);
        if !matches!(already_reaped, Ok(Some(_))) {
            let _ = child.signal(SignalKind::Kill);
        }
        let group_terminated = self.group.terminate();
        let outcome = child
            .wait_timeout(Duration::from_secs(2))
            .map_err(other)?
            .ok_or_else(|| io::Error::other("terminal child not reaped"))?;
        self.group.confirm_child_reaped()?;
        group_terminated?;
        self.group.cleanup()?;
        self.finished = true;
        Ok(outcome)
    }
}

impl Drop for Process<'_> {
    fn drop(&mut self) {
        if !self.finished && self.finish().is_err() {
            if let Some(child) = self.child.take() {
                self.group.retain_unreaped(child);
            }
            tracing::error!("terminal process cleanup pending recovery");
        }
    }
}

fn open_pty(size: TerminalSize) -> io::Result<(OwnedFd, OwnedFd)> {
    let flags = OpenptFlags::RDWR | OpenptFlags::CLOEXEC | OpenptFlags::NOCTTY;
    let master = openpt(flags)?;
    unlockpt(&master)?;
    let slave = ioctl_tiocgptpeer(&master, flags)?;
    fcntl_setfl(&master, fcntl_getfl(&master)? | OFlags::NONBLOCK)?;
    resize(&master, size)?;
    Ok((master, slave))
}

pub(crate) fn resize(fd: impl std::os::fd::AsFd, size: TerminalSize) -> io::Result<()> {
    tcsetwinsize(
        fd,
        Winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )?;
    Ok(())
}

pub(crate) fn terminal_size(fd: impl std::os::fd::AsFd) -> io::Result<TerminalSize> {
    let size = tcgetwinsize(fd)?;
    Ok(TerminalSize { rows: size.ws_row, cols: size.ws_col })
}

fn other(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}
