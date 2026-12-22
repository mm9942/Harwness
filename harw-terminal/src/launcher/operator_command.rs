//! Dedicated launcher for human noninteractive jobs of one configured profile.

use std::io::{self, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use harw_job_core::ExitOutcome;
use harw_job_exec::{OwnerHostStdio, TerminalDirectoryIdentity, TerminalTrace};
use harw_protocol::operator_command::{
    ExpressionProfile, ProfileInfo, Refusal, is_owner_host_profile,
};
use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use serde::Deserialize;

use super::{
    CLEANUP_RETRY, Cgroups, Leases, Process, Slot, bind_listener, launch_plan, other,
    prepare_launcher_account, socket_cancelled_before_release, spawn_traced,
    workspace_config_valid,
};
use crate::operator_command::local as command;
use crate::{ExecutionScope, local, state};

const MAX_WORKERS: usize = 6;

/// The protected file as written. Exactly one of `profile` and `expression`
/// must be set.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    #[serde(default)]
    execution_scope: ExecutionScope,
    uid: u32,
    gateway_uid: u32,
    #[serde(default)]
    profile: Option<ProfileInfo>,
    #[serde(default)]
    expression: Option<ExpressionProfile>,
    workspace: Option<PathBuf>,
    cgroup_root: PathBuf,
    state_dir: PathBuf,
    state_dir_identity: TerminalDirectoryIdentity,
    socket: PathBuf,
    trampoline: PathBuf,
}

/// The one thing this launcher may run.
enum Offer {
    Fixed(ProfileInfo),
    /// The interpreter is fixed. Each request adds one expression argument.
    Expression(ExpressionProfile),
}

impl Offer {
    fn new(
        profile: Option<ProfileInfo>,
        expression: Option<ExpressionProfile>,
    ) -> io::Result<Self> {
        match (profile, expression) {
            (Some(profile), None) => Ok(Self::Fixed(profile)),
            (None, Some(profile)) => Ok(Self::Expression(profile)),
            _ => Err(io::Error::other(
                "operator command launcher needs exactly one profile",
            )),
        }
    }

    fn id(&self) -> &str {
        match self {
            Self::Fixed(profile) => &profile.id,
            Self::Expression(profile) => &profile.id,
        }
    }

    fn account(&self) -> &str {
        match self {
            Self::Fixed(profile) => &profile.account,
            Self::Expression(profile) => &profile.account,
        }
    }

    fn argv(&self) -> &[String] {
        match self {
            Self::Fixed(profile) => &profile.argv,
            Self::Expression(profile) => &profile.interpreter,
        }
    }

    fn is_valid(&self) -> bool {
        match self {
            Self::Fixed(profile) => profile.is_valid(),
            Self::Expression(profile) => profile.is_valid(),
        }
    }

    fn fingerprint(&self) -> Result<[u8; 32], Refusal> {
        match self {
            Self::Fixed(profile) => profile.fingerprint(),
            Self::Expression(profile) => profile.fingerprint(),
        }
    }

    /// The arguments after the program. An expression stays exactly one
    /// argument after the interpreter's trailing `-c`.
    fn arguments(&self, expression: Option<String>) -> Vec<String> {
        self.argv()[1..].iter().cloned().chain(expression).collect()
    }
}

struct Config {
    execution_scope: ExecutionScope,
    uid: u32,
    gateway_uid: u32,
    offer: Offer,
    workspace: Option<PathBuf>,
    cgroup_root: PathBuf,
    state_dir: PathBuf,
    state_dir_identity: TerminalDirectoryIdentity,
    socket: PathBuf,
    trampoline: PathBuf,
}

impl Config {
    fn load(path: &Path) -> io::Result<Self> {
        let mut bytes = Vec::new();
        state::root_file(path)?.take(8193).read_to_end(&mut bytes)?;
        if bytes.len() > 8192 {
            return Err(io::Error::other(
                "operator command launcher config is oversized",
            ));
        }
        let file: ConfigFile = serde_json::from_slice(&bytes)?;
        let config = Self {
            execution_scope: file.execution_scope,
            uid: file.uid,
            gateway_uid: file.gateway_uid,
            offer: Offer::new(file.profile, file.expression)?,
            workspace: file.workspace,
            cgroup_root: file.cgroup_root,
            state_dir: file.state_dir,
            state_dir_identity: file.state_dir_identity,
            socket: file.socket,
            trampoline: file.trampoline,
        };
        if !config
            .execution_scope
            .permits_uid_pair(config.gateway_uid, config.uid)
            || config.uid != rustix::process::getuid().as_raw()
            || config.uid != rustix::process::geteuid().as_raw()
            || !config.offer.is_valid()
            || is_owner_host_profile(config.offer.id())
                != (config.execution_scope == ExecutionScope::OwnerHost)
            || config
                .workspace
                .as_ref()
                .is_some_and(|work| !work.is_absolute())
            || !config.state_dir.is_absolute()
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
            || config.execution_scope == ExecutionScope::Isolated
                && (config.state_dir.starts_with("/root") || config.socket.starts_with("/root"))
        {
            return Err(io::Error::other(
                "invalid operator command launcher identity or paths",
            ));
        }
        if config.execution_scope == ExecutionScope::OwnerHost {
            state::root_private_dir(&config.state_dir)?;
            local::check_owner_socket_path(&config.socket)?;
        }
        let program = Path::new(&config.offer.argv()[0]);
        for path in [program, &config.trampoline, Path::new("/usr/bin/true")] {
            verify_executable(path)?;
        }
        Ok(config)
    }
}

fn verify_executable(path: &Path) -> io::Result<()> {
    // Use the trusted-path walker on the original configured executable. A
    // symlinked executable may be configured by its canonical trusted path.
    let mode = state::root_file(path)?.metadata()?.mode();
    if mode & 0o111 == 0 || mode & 0o6000 != 0 {
        return Err(io::Error::other(
            "operator command executable must be an ordinary executable",
        ));
    }
    Ok(())
}

struct Launcher {
    config: Config,
    profile: [u8; 32],
    custody: [u8; 32],
    cgroups: Cgroups,
    leases: Mutex<Leases>,
    workers: AtomicUsize,
}

/// Start the listener under the account selected by its protected profile.
pub fn serve(config: &Path) -> io::Result<()> {
    let config = Config::load(config)?;
    prepare_launcher_account(config.execution_scope)?;
    let cgroups = Cgroups::open(
        &config.cgroup_root,
        config.execution_scope,
        config.workspace.as_deref(),
        config.state_dir.clone(),
        config.state_dir_identity,
    )?;
    let launcher = Arc::new(Launcher {
        profile: config
            .offer
            .fingerprint()
            .map_err(|_| io::Error::other("invalid launch profile"))?,
        custody: cgroups.authority()?,
        config,
        cgroups,
        leases: Mutex::new(Leases::new()),
        workers: AtomicUsize::new(0),
    });
    launcher.probe()?;
    if launcher.config.execution_scope == ExecutionScope::Isolated {
        let custody = serde_json::to_string(&launcher.custody)?;
        eprintln!("operator command launcher custody {custody}");
    }
    let listener = bind_listener(
        &launcher.config.socket,
        launcher.config.uid,
        launcher.config.execution_scope,
    )?;
    let weak = Arc::downgrade(&launcher);
    std::thread::Builder::new()
        .name("harw-command-cleanup".into())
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
    for incoming in listener.incoming() {
        let socket = match incoming {
            Ok(socket) => socket,
            Err(_) => {
                std::thread::sleep(CLEANUP_RETRY);
                continue;
            }
        };
        if local::peer_uid(&socket).ok() != Some(launcher.config.gateway_uid) {
            continue;
        }
        if launcher.workers.fetch_add(1, Ordering::AcqRel) >= MAX_WORKERS {
            launcher.workers.fetch_sub(1, Ordering::AcqRel);
            continue;
        }
        let current = Arc::clone(&launcher);
        if std::thread::Builder::new()
            .name("harw-command-lease".into())
            .spawn(move || {
                let _slot = Slot(&current.workers);
                if current.handle(&socket).is_err() {
                    let _ = (&socket).write_all(&[local::FAILED]);
                }
            })
            .is_err()
        {
            launcher.workers.fetch_sub(1, Ordering::AcqRel);
        }
    }
    Err(io::Error::other("operator command launcher listener ended"))
}

impl Launcher {
    fn probe(&self) -> io::Result<()> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let (mut process, trace, _out, _err) =
            self.prepare(&id, Path::new("/usr/bin/true"), Vec::new())?;
        trace.confirm_exec(Duration::from_secs(1))?;
        self.cgroups.check_state_path()?;
        trace.release()?;
        let outcome = process
            .child()?
            .wait_timeout(Duration::from_secs(1))
            .map_err(other)?;
        if outcome != Some(ExitOutcome::Exited(0)) {
            return Err(io::Error::other("operator command startup probe failed"));
        }
        process.group.terminate()?;
        process.group.seed_cleanup_probe()?;
        process.finish()?;
        Ok(())
    }

    fn handle(&self, mut socket: &UnixStream) -> io::Result<()> {
        socket.set_read_timeout(Some(local::OPEN_TIMEOUT))?;
        socket.set_write_timeout(Some(local::OPEN_TIMEOUT))?;
        let mut header = [0; 4];
        let mut profile = [0; 32];
        socket.read_exact(&mut header)?;
        socket.read_exact(&mut profile)?;
        if &header[..3] != command::MAGIC || profile != self.profile {
            return Err(io::Error::other(
                "operator command launcher profile mismatch",
            ));
        }
        let operation = header[3];
        if operation == command::PROBE {
            self.cgroups.check_available()?;
            socket.write_all(&[command::READY])?;
            return socket.write_all(&self.custody);
        }
        let mut custody = [0; 32];
        socket.read_exact(&mut custody)?;
        if custody != self.custody {
            return Err(io::Error::other(
                "operator command launcher custody changed",
            ));
        }
        if operation == command::RECOVER {
            let mut id = [0; 32];
            socket.read_exact(&mut id)?;
            let id = std::str::from_utf8(&id).map_err(other)?;
            if !state::valid_id(id) {
                return Err(io::Error::other("invalid operator command lease"));
            }
            let active = self.leases.lock().map_err(other)?.cancel_active(id);
            let cleaned = !active && self.cgroups.retry_cleanup(id)?;
            return socket.write_all(&[if cleaned {
                command::READY
            } else {
                local::FAILED
            }]);
        }
        let expression = match (&self.config.offer, operation) {
            (Offer::Fixed(_), command::PREPARE) => {
                self.cgroups.check_available()?;
                None
            }
            (Offer::Expression(_), command::PREPARE_EXPRESSION) => {
                self.cgroups.check_available()?;
                // The text follows only after this launcher confirmed the header.
                socket.write_all(&[command::READY])?;
                Some(command::receive_expression(socket)?)
            }
            _ => return Err(io::Error::other("invalid operator command operation")),
        };
        let args = self.config.offer.arguments(expression);
        let id = self.leases.lock().map_err(other)?.prepare(socket)?;
        let result = self.run(socket, &id, args);
        let mut leases = self.leases.lock().map_err(other)?;
        leases.retire(&id);
        if !self.cgroups.cleaned(&id) {
            self.cgroups.schedule_cleanup(&id);
        }
        result
    }

    fn prepare(
        &self,
        id: &str,
        program: &Path,
        args: Vec<String>,
    ) -> io::Result<(Process<'_>, TerminalTrace, OwnedFd, OwnedFd)> {
        verify_executable(program)?;
        verify_executable(&self.config.trampoline)?;
        let group = self.cgroups.create(id)?;
        let (stdout, out_write) = io::pipe()?;
        let (stderr, err_write) = io::pipe()?;
        let stdout = OwnedFd::from(stdout);
        let stderr = OwnedFd::from(stderr);
        for read in [&stdout, &stderr] {
            fcntl_setfl(read, fcntl_getfl(read)? | OFlags::NONBLOCK)?;
        }
        let (plan, cwd) = launch_plan(
            self.config.execution_scope,
            OwnerHostStdio::Pipes,
            &self.cgroups,
            &group,
            self.config.uid,
            program,
            args,
        )?;
        let (process, trace) = spawn_traced(
            group,
            &self.cgroups,
            &self.config.trampoline,
            self.config.offer.account(),
            &plan,
            &cwd,
            |cmd| {
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::from(out_write))
                    .stderr(Stdio::from(err_write));
                Ok(())
            },
        )?;
        Ok((process, trace, stdout, stderr))
    }

    fn run(&self, mut socket: &UnixStream, id: &str, args: Vec<String>) -> io::Result<()> {
        let program = Path::new(&self.config.offer.argv()[0]);
        let (mut process, trace, stdout, stderr) = self.prepare(id, program, args)?;
        let readiness = process.child()?.readiness_fd().map_err(other)?;
        local::send_prepared(socket, id)?;
        let mut decision = [0];
        socket.read_exact(&mut decision)?;
        if decision == [command::STOP] {
            process.finish()?;
            return socket.write_all(&[command::READY]);
        }
        if decision != [command::COMMIT] || socket_cancelled_before_release(socket)? {
            return Err(io::Error::other(
                "operator command lease ended before commit",
            ));
        }
        self.leases.lock().map_err(other)?.commit(id)?;
        trace.confirm_exec(Duration::from_secs(1))?;
        command::send_pipes(socket, &stdout, &stderr)?;
        socket.read_exact(&mut decision)?;
        if decision == [command::STOP] {
            process.finish()?;
            return socket.write_all(&[command::READY]);
        }
        if decision != [command::RELEASE] {
            return Err(io::Error::other(
                "operator command exec release was not authorized",
            ));
        }

        let deadline = self.leases.lock().map_err(other)?.release(id, || {
            self.cgroups.check_state_path()?;
            if socket_cancelled_before_release(socket)? {
                return Err(io::Error::other(
                    "operator command lease ended before release",
                ));
            }
            // Measure execution time from before releasing the verified image.
            // Sending STARTED and waiting for cleanup cannot extend its lifetime.
            let deadline = Instant::now() + command::MAX_RUNTIME;
            trace.release()?;
            Ok(deadline)
        })?;
        drop(stdout);
        drop(stderr);
        socket.write_all(&[command::STARTED])?;
        let cause = wait_for_completion(socket, &readiness, deadline)?;
        let outcome = process.finish()?;
        command::send_completion(socket, cause, outcome)
    }
}

fn wait_for_completion(
    socket: &UnixStream,
    readiness: &OwnedFd,
    deadline: Instant,
) -> io::Result<command::CompletionCause> {
    use command::CompletionCause;
    let mut watched = [
        PollFd::new(socket, PollFlags::IN | PollFlags::RDHUP),
        PollFd::new(readiness, PollFlags::IN),
    ];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout = remaining.try_into().map_err(other)?;
        match poll(&mut watched, Some(&timeout)) {
            Err(rustix::io::Errno::INTR) => {
                if remaining.is_zero() {
                    return Ok(CompletionCause::TimedOut);
                }
            }
            Ok(_) if watched[1].revents().contains(PollFlags::IN) => {
                return Ok(CompletionCause::Observed);
            }
            Ok(_) if Instant::now() >= deadline => return Ok(CompletionCause::TimedOut),
            Ok(0) => {}
            Ok(_) => return Ok(CompletionCause::Observed),
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed() -> ProfileInfo {
        ProfileInfo {
            id: "shell".into(),
            account: "harw_shell".into(),
            cwd: "scratch".into(),
            argv: vec!["/usr/bin/bash".into(), "-c".into()],
        }
    }

    fn expression() -> ExpressionProfile {
        ExpressionProfile {
            id: "shell".into(),
            account: "harw_shell".into(),
            cwds: vec!["scratch".into()],
            interpreter: vec!["/usr/bin/bash".into(), "-c".into()],
        }
    }

    #[test]
    fn a_launcher_serves_exactly_one_kind_of_profile() -> io::Result<()> {
        assert!(Offer::new(None, None).is_err());
        assert!(Offer::new(Some(fixed()), Some(expression())).is_err());
        let fixed = Offer::new(Some(fixed()), None)?;
        let expression = Offer::new(None, Some(expression()))?;
        assert!(fixed.is_valid() && expression.is_valid());
        // Same ID, account, folder and arguments, still another launcher.
        assert_ne!(
            fixed.fingerprint().expect("fixed profile"),
            expression.fingerprint().expect("expression profile")
        );
        Ok(())
    }

    #[test]
    fn an_expression_stays_one_argument_after_the_interpreter() -> io::Result<()> {
        let text = "printf '%s\\n' \"a b\"; id\nuname -a";
        assert_eq!(
            Offer::new(None, Some(expression()))?.arguments(Some(text.into())),
            ["-c", text]
        );
        assert_eq!(Offer::new(Some(fixed()), None)?.arguments(None), ["-c"]);
        Ok(())
    }

    #[test]
    fn launcher_deadline_expires_without_a_gateway_stop_message() -> io::Result<()> {
        let (_gateway, launcher) = UnixStream::pair()?;
        let (reader, _writer) = io::pipe()?;
        let readiness = OwnedFd::from(reader);
        let deadline = Instant::now() + Duration::from_millis(10);
        assert_eq!(
            wait_for_completion(&launcher, &readiness, deadline)?,
            command::CompletionCause::TimedOut
        );
        assert!(Instant::now() >= deadline);
        Ok(())
    }

    #[test]
    fn already_observed_process_exit_preserves_its_normal_cause() -> io::Result<()> {
        let (_gateway, launcher) = UnixStream::pair()?;
        let (reader, mut writer) = io::pipe()?;
        writer.write_all(b"ready")?;
        assert_eq!(
            wait_for_completion(&launcher, &OwnedFd::from(reader), Instant::now())?,
            command::CompletionCause::Observed
        );
        Ok(())
    }
}
