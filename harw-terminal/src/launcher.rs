//! Fixed-profile launcher running under its provisioned account.

mod cgroup;
mod leases;
pub mod operator_command;
mod workspace;

use std::fs::Permissions;
use std::io::{self, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use harw_job_core::{EnforcementState, ExitOutcome};
use harw_job_exec::{
    CgroupJoin, ExecPlanV1, OWNER_HOST_CWD, OwnerHostSetup, OwnerHostStdio,
    TerminalDirectoryIdentity, TerminalSetup, TerminalTrace, TrampolineCommand, unsandboxed_report,
};
use harw_job_linux::{
    LinuxProcess, ProcessError, RlimitResource, RlimitSet, RlimitValue, SignalKind,
};
use harw_protocol::terminal::TerminalSize;
use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, fcntl_getfl, fcntl_setfl, openat, openat2};
use rustix::pty::{OpenptFlags, ioctl_tiocgptpeer, openpt, unlockpt};
use rustix::termios::{Winsize, tcgetwinsize, tcsetwinsize};
use serde::Deserialize;

use crate::{ExecutionScope, local, state};
use cgroup::{Cgroups, OwnedCgroup, directory_flags};
use leases::Leases;

const MAX_WORKERS: usize = 12;
const CLEANUP_RETRY: Duration = Duration::from_millis(250);
/// Hard ceiling per lease. The broker's configured lifetime stays within it.
pub(crate) const MAX_LIFETIME: Duration = Duration::from_secs(8 * 60 * 60);

/// Private launch configuration. Loaded only from a root-owned startup file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    execution_scope: ExecutionScope,
    uid: u32,
    gateway_uid: u32,
    account: String,
    program: PathBuf,
    args: Vec<String>,
    probe_args: Vec<String>,
    workspace: Option<PathBuf>,
    cgroup_root: PathBuf,
    state_dir: PathBuf,
    state_dir_identity: TerminalDirectoryIdentity,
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
        if !config
            .execution_scope
            .permits_uid_pair(config.gateway_uid, caller)
            || config.uid != caller
            || rustix::process::getuid().as_raw() != caller
            || !state::valid_profile(&config.account)
            || !valid_args(&config.args)
            || config.probe_args.is_empty()
            || !valid_args(&config.probe_args)
            || !config.socket.is_absolute()
            || !workspace_config_valid(
                config.execution_scope,
                config.workspace.as_deref(),
                &config.state_dir,
                &config.socket,
            )
            || ["/usr", "/bin", "/lib", "/lib64"]
                .iter()
                .any(|root| config.state_dir.starts_with(root) || config.socket.starts_with(root))
        {
            return Err(io::Error::other("invalid terminal launcher profile"));
        }
        if config.execution_scope == ExecutionScope::OwnerHost {
            if config.account != "root" {
                return Err(io::Error::other(
                    "owner host terminal must use the root account",
                ));
            }
            state::root_private_dir(&config.state_dir)?;
            local::check_owner_socket_path(&config.socket)?;
        }
        Ok(config)
    }

    fn verify_executables(&self) -> io::Result<()> {
        for executable in [&self.program, &self.trampoline] {
            let mode = state::root_file(executable)?.metadata()?.mode();
            if mode & 0o111 == 0 || mode & 0o6000 != 0 {
                return Err(io::Error::other(
                    "terminal launch binaries must be ordinary executables",
                ));
            }
        }
        Ok(())
    }
}

struct Launcher {
    config: Config,
    cgroups: Cgroups,
    authority: local::LauncherIdentity,
    probe_passed: AtomicBool,
    sessions: AtomicUsize,
    leases: std::sync::Mutex<Leases>,
}

/// Serve the one fixed profile defined in the root-owned configuration file.
/// The service manager runs this binary under the configured profile account.
pub fn serve(config: &Path) -> io::Result<()> {
    let config = Config::read(config)?;
    prepare_launcher_account(config.execution_scope)?;
    let cgroups = Cgroups::open(
        &config.cgroup_root,
        config.execution_scope,
        config.workspace.as_deref(),
        config.state_dir.clone(),
        config.state_dir_identity,
    )?;
    let launcher = Arc::new(Launcher {
        authority: cgroups.authority()?,
        config,
        cgroups,
        probe_passed: AtomicBool::new(false),
        sessions: AtomicUsize::new(0),
        leases: std::sync::Mutex::new(Leases::new()),
    });
    let listener = bind_listener(
        &launcher.config.socket,
        launcher.config.uid,
        launcher.config.execution_scope,
    )?;
    let weak = Arc::downgrade(&launcher);
    std::thread::Builder::new()
        .name("harw-terminal-cleanup".into())
        .spawn(move || {
            while let Some(launcher) = weak.upgrade() {
                if launcher.cgroups.check_state_path().is_err() {
                    launcher
                        .leases
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .cancel_all();
                }
                launcher.cgroups.retry_pending();
                drop(launcher);
                std::thread::sleep(CLEANUP_RETRY);
            }
        })?;
    let probe_id = uuid::Uuid::new_v4().simple().to_string();
    match launcher.probe(&probe_id) {
        Ok(()) => launcher.probe_passed.store(true, Ordering::Release),
        Err(error) => {
            launcher.queue_unresolved(&probe_id);
            tracing::error!(%error, "terminal launcher startup probe failed");
        }
    }
    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(stream) => stream,
            Err(error) => {
                tracing::warn!(%error, "terminal launcher accept failed");
                std::thread::sleep(CLEANUP_RETRY);
                continue;
            }
        };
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
    fn probe(&self, id: &str) -> io::Result<()> {
        self.config.verify_executables()?;
        let (mut process, trace, _master) = self.prepare(
            id,
            TerminalSize { rows: 24, cols: 80 },
            &self.config.probe_args,
            None,
        )?;
        trace.confirm_exec(Duration::from_secs(1))?;
        self.cgroups.check_state_path()?;
        trace.release()?;
        let passed = process
            .child()?
            .wait_timeout(Duration::from_secs(1))
            .map_err(other)?
            == Some(ExitOutcome::Exited(0));
        if passed {
            process.group.terminate()?;
            process.group.seed_cleanup_probe()?;
        }
        process.finish()?;
        if !passed {
            return Err(io::Error::other(
                "configured terminal program failed its startup probe",
            ));
        }
        Ok(())
    }

    fn queue_unresolved(&self, id: &str) {
        if !self.cgroups.cleaned(id) {
            self.cgroups.schedule_cleanup(id);
            tracing::error!(
                terminal_id = id,
                "terminal launcher requires exact cgroup recovery"
            );
        }
    }

    fn check_ready(&self) -> io::Result<()> {
        if !self.probe_passed.load(Ordering::Acquire) {
            return Err(io::Error::other(
                "terminal launcher startup probe unavailable",
            ));
        }
        self.cgroups.check_available()
    }

    fn handle(&self, mut socket: &UnixStream) -> io::Result<()> {
        socket.set_read_timeout(Some(local::OPEN_TIMEOUT))?;
        socket.set_write_timeout(Some(local::OPEN_TIMEOUT))?;
        let mut opcode = [0];
        socket.read_exact(&mut opcode)?;
        if opcode == [local::probe_opcode(self.config.execution_scope)] {
            self.check_ready()?;
            socket.write_all(&[local::READY])?;
            return socket.write_all(&self.authority);
        }
        let mut authority = [0; 32];
        socket.read_exact(&mut authority)?;
        let chooses_directory = opcode == [local::PREPARE_IN];
        if chooses_directory {
            // Confirm the operation before any check can fail. FAILED in place
            // of this byte then only comes from a launcher without it.
            socket.write_all(&[local::READY])?;
        }
        if authority != self.authority {
            return Err(io::Error::other("terminal launcher custody changed"));
        }
        if opcode == [local::RECOVER] || opcode == [local::ACTIVITY] {
            let mut id = [0; 32];
            socket.read_exact(&mut id)?;
            let id = std::str::from_utf8(&id).map_err(other)?;
            if !state::valid_id(id) {
                return Err(io::Error::other("invalid terminal lease"));
            }
            if opcode == [local::ACTIVITY] {
                let (activity, observation) = self.cgroups.activity_file(id)?;
                let observation = observation.filter(|_| {
                    self.leases
                        .try_lock()
                        .is_ok_and(|leases| leases.released(id))
                });
                return local::send_activity(socket, &activity, id, observation);
            }
            let active = self.leases.lock().map_err(other)?.cancel_active(id);
            let cleaned = !active && self.cgroups.retry_cleanup(id)?;
            return socket.write_all(&[if cleaned { local::READY } else { local::FAILED }]);
        }
        if opcode != [local::PREPARE] && !chooses_directory {
            return Err(io::Error::other("invalid terminal launcher request"));
        }
        self.check_ready()?;
        let mut dimensions = [0; 4];
        socket.read_exact(&mut dimensions)?;
        let size = TerminalSize {
            rows: u16::from_be_bytes([dimensions[0], dimensions[1]]),
            cols: u16::from_be_bytes([dimensions[2], dimensions[3]]),
        }
        .validate()
        .map_err(other)?;
        // Open the folder before reserving a lease. Every created lease leaves a
        // journal tombstone, and a mistyped folder must not use one up.
        let directory = if chooses_directory {
            let path = local::receive_directory(socket)?;
            match open_start_directory(self.config.execution_scope, path) {
                Ok(directory) => Some(directory),
                Err(_) => return socket.write_all(&[local::DIRECTORY_REFUSED]),
            }
        } else {
            None
        };
        let id = self.leases.lock().map_err(other)?.prepare(socket)?;
        let result = self.run_lease(socket, &id, size, directory);
        let mut leases = self.leases.lock().map_err(other)?;
        leases.retire(&id);
        self.queue_unresolved(&id);
        result
    }

    fn run_lease(
        &self,
        mut socket: &UnixStream,
        id: &str,
        size: TerminalSize,
        directory: Option<StartDirectory>,
    ) -> io::Result<()> {
        let (mut process, trace, master) = self.prepare(id, size, &self.config.args, directory)?;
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
        self.cgroups.check_state_path()?;
        local::send_descriptor(socket, &master)?;
        if self.config.execution_scope == ExecutionScope::OwnerHost {
            socket.read_exact(&mut decision)?;
            if decision != [local::RELEASE] {
                return Err(io::Error::other(
                    "owner host terminal release was not authorized",
                ));
            }
        }
        self.leases.lock().map_err(other)?.release(id, || {
            self.cgroups.check_state_path()?;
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
        directory: Option<StartDirectory>,
    ) -> io::Result<(Process<'_>, TerminalTrace, OwnedFd)> {
        let group = self.cgroups.create(id)?;
        let (master, slave) = open_pty(size)?;
        let (mut plan, cwd) = launch_plan(
            self.config.execution_scope,
            OwnerHostStdio::Pty,
            &self.cgroups,
            &group,
            self.config.uid,
            &self.config.program,
            shell_arguments(&self.config.program, args),
        )?;
        if let Some(StartDirectory { path, pinned }) = &directory {
            let setup = plan.owner_host.as_mut().ok_or_else(|| {
                io::Error::other("only an owner host terminal can start in a chosen folder")
            })?;
            setup.directory = Some((path.clone(), TerminalDirectoryIdentity::from_fd(pinned)?));
        }
        let (process, trace) = spawn_traced(
            group,
            &self.cgroups,
            &self.config.trampoline,
            &self.config.account,
            &plan,
            &cwd,
            |command| {
                command
                    .env("TERM", "xterm-256color")
                    .stdin(Stdio::from(slave.try_clone()?))
                    .stdout(Stdio::from(slave.try_clone()?))
                    .stderr(Stdio::from(slave));
                Ok(())
            },
        )?;
        // Held until the child has compared its working directory, so that the
        // pinned inode number cannot be reused before then.
        drop(directory);
        Ok((process, trace, master))
    }
}

/// A start folder that the owner chose, opened before the lease exists.
struct StartDirectory {
    path: PathBuf,
    pinned: OwnedFd,
}

/// Pin the exact folder without following a link in any part of its path.
/// There is no fallback to another folder.
fn open_start_directory(scope: ExecutionScope, path: PathBuf) -> io::Result<StartDirectory> {
    if scope == ExecutionScope::Isolated {
        // Every contained lease gets a new, empty workspace whose name no client
        // can know, so no existing folder can be below it. The other folders
        // under the workspace root belong to other leases or are verified-empty
        // tombstones. Starting there would cross sessions and break cleanup.
        return Err(io::Error::other(
            "contained terminals start in their own workspace",
        ));
    }
    let pinned = openat2(
        CWD,
        &path,
        directory_flags(),
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?;
    // Reading a folder does not prove that it can be entered.
    openat(&pinned, ".", directory_flags(), Mode::empty())?;
    Ok(StartDirectory { path, pinned })
}

fn workspace_config_valid(
    scope: ExecutionScope,
    workspace: Option<&Path>,
    state: &Path,
    socket: &Path,
) -> bool {
    match (scope, workspace) {
        (ExecutionScope::Isolated, Some(work)) => {
            !state.starts_with(work) && !socket.starts_with(work) && !work.starts_with(state)
        }
        (ExecutionScope::OwnerHost, None) => state != Path::new(OWNER_HOST_CWD),
        _ => false,
    }
}

fn prepare_launcher_account(scope: ExecutionScope) -> io::Result<()> {
    if scope == ExecutionScope::Isolated {
        rustix::thread::set_no_new_privs(true)?;
        if harw_job_linux::capabilities::drop_capabilities(&[], true).map_err(other)?
            != EnforcementState::Enforced
        {
            return Err(io::Error::other("launcher capabilities were not dropped"));
        }
    }
    Ok(())
}

fn bind_listener(socket: &Path, uid: u32, scope: ExecutionScope) -> io::Result<UnixListener> {
    if scope == ExecutionScope::OwnerHost {
        local::check_owner_socket_path(socket)?;
    } else {
        let parent = socket
            .parent()
            .ok_or_else(|| io::Error::other("launcher socket needs a parent directory"))?;
        let mut components = socket.components();
        if components.next() != Some(Component::RootDir)
            || components.any(|part| !matches!(part, Component::Normal(_)))
            || socket.file_name().is_none()
            || parent.canonicalize()? != parent
        {
            return Err(io::Error::other(
                "launcher socket must use a canonical path",
            ));
        }
        let metadata = parent.metadata()?;
        if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o022 != 0 {
            return Err(io::Error::other(
                "launcher socket parent must be launcher-owned and non-writable by others",
            ));
        }
    }
    if socket
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_socket() && meta.uid() == uid)
    {
        match UnixStream::connect(socket) {
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {}
            _ => return Err(io::Error::other("launcher socket is already in use")),
        }
        std::fs::remove_file(socket)?;
    }
    let listener = UnixListener::bind(socket)?;
    let mode = if scope == ExecutionScope::OwnerHost {
        0o600
    } else {
        0o660
    };
    std::fs::set_permissions(socket, Permissions::from_mode(mode))?;
    Ok(listener)
}

fn launch_plan(
    scope: ExecutionScope,
    stdio: OwnerHostStdio,
    cgroups: &Cgroups,
    group: &OwnedCgroup<'_>,
    uid: u32,
    program: &Path,
    args: Vec<String>,
) -> io::Result<(ExecPlanV1, PathBuf)> {
    if scope == ExecutionScope::OwnerHost {
        let mut plan = ExecPlanV1::new(program)
            .with_args(args)
            .with_cgroup(CgroupJoin {
                root: cgroups.root().into(),
                relative: group.name.clone(),
                limits: None,
            });
        plan.owner_host = Some(OwnerHostSetup {
            supervisor_pid: std::process::id(),
            cgroup: group.placement.clone(),
            cwd_identity: cgroups.owner_cwd_identity()?,
            stdio,
            directory: None,
        });
        return Ok((plan, PathBuf::from(OWNER_HOST_CWD)));
    }
    let (mut plan, setup) = contained_plan(cgroups, group, uid, program, args)?;
    let cwd = setup.workspace.clone();
    match stdio {
        OwnerHostStdio::Pty => plan.terminal = Some(setup),
        OwnerHostStdio::Pipes => {
            plan.operator_command = Some(harw_job_exec::OperatorCommandSetup(setup))
        }
    }
    Ok((plan, cwd))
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
    limits.set(
        RlimitResource::FileSize,
        RlimitValue::fixed(256 * 1024 * 1024),
    );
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

fn spawn_traced<'a>(
    mut group: OwnedCgroup<'a>,
    cgroups: &Cgroups,
    trampoline: &Path,
    account: &str,
    plan: &ExecPlanV1,
    workspace: &Path,
    configure: impl FnOnce(&mut std::process::Command) -> io::Result<()>,
) -> io::Result<(Process<'a>, TerminalTrace)> {
    let mut launch =
        TrampolineCommand::new(trampoline, plan, &cgroups.state_dir()).map_err(other)?;
    // Only the working directory follows a chosen start folder. HOME and TMPDIR
    // stay as they are, and the child verifies where it really started.
    let start = plan
        .owner_host
        .as_ref()
        .and_then(|setup| setup.directory.as_ref())
        .map_or(workspace, |(path, _)| path.as_path());
    let result = (|| {
        let command = launch.command_mut();
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env("HOME", workspace)
            .env(
                "TMPDIR",
                if plan.owner_host.is_some() {
                    Path::new("/tmp")
                } else {
                    workspace
                },
            )
            .env("HISTFILE", "/dev/null")
            .env("HISTSIZE", "0")
            .env("HISTFILESIZE", "0")
            .env("USER", account)
            .env("LOGNAME", account)
            .current_dir(start);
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
        let setup_proven = launch.read_report().map_err(other)?.is_some_and(|report| {
            if plan.owner_host.is_some() {
                // The traced stop witnesses successful root/cwd/stdio/placement checks.
                // The sandbox report records the deliberately unrestricted policy.
                return report == unsandboxed_report();
            }
            [
                report.filesystem,
                report.resource_limits,
                report.no_new_privs,
                report.capabilities,
                report.network,
            ]
            .iter()
            .all(|state| *state == EnforcementState::Enforced)
        });
        if !setup_proven {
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
    Ok(TerminalSize {
        rows: size.ws_row,
        cols: size.ws_col,
    })
}

fn other(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_start_folder_is_an_existing_directory_without_links_in_its_path() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().canonicalize()?;
        let project = base.join("parent/project");
        std::fs::create_dir_all(&project)?;
        std::fs::write(base.join("file"), b"")?;
        symlink(&project, base.join("link"))?;
        symlink(base.join("parent"), base.join("linked-parent"))?;

        let open = |path: PathBuf| open_start_directory(ExecutionScope::OwnerHost, path);
        let opened = open(project.clone())?;
        assert_eq!(opened.path, project);
        assert_eq!(
            TerminalDirectoryIdentity::from_fd(&opened.pinned)?,
            TerminalDirectoryIdentity::from_fd(std::fs::File::open(&project)?)?
        );
        for refused in ["missing", "file", "link", "linked-parent/project"] {
            assert!(open(base.join(refused)).is_err(), "{refused}");
        }
        std::fs::remove_dir(&project)?;
        assert!(open(project).is_err());
        Ok(())
    }

    #[test]
    fn contained_profiles_refuse_every_chosen_folder() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().canonicalize()?;
        let lease = base.join("workspaces/terminal-0123456789abcdef0123456789abcdef");
        std::fs::create_dir_all(&lease)?;
        for path in [base.join("workspaces"), lease, base] {
            assert!(open_start_directory(ExecutionScope::Isolated, path).is_err());
        }
        Ok(())
    }
}
