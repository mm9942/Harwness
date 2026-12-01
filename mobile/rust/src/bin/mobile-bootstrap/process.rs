//! Owns the subprocesses of the opt-in foreground phone test launcher.

use std::env;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process};
use tokio::process::{Child as AsyncChild, Command as AsyncCommand};

use super::{Binaries, PROVIDER_ENV, SMOKE_MODEL, SMOKE_RESPONSE};

pub(super) struct FixtureProcesses<'a> {
    home: &'a Path,
    runtime_dir: &'a Path,
    workspace: &'a Path,
}

impl<'a> FixtureProcesses<'a> {
    pub(super) fn new(home: &'a Path, runtime_dir: &'a Path, workspace: &'a Path) -> Self {
        Self {
            home,
            runtime_dir,
            workspace,
        }
    }

    pub(super) fn auth_hub(
        &self,
        bin: &Path,
        config: &Path,
        socket: &Path,
    ) -> io::Result<AsyncChild> {
        self.command(bin)
            .arg("--config")
            .arg(config)
            .arg("--socket")
            .arg(socket)
            .spawn()
    }

    pub(super) fn smoke_provider(&self) -> io::Result<AsyncChild> {
        self.command(Path::new("python3"))
            .args([
                "-u",
                "-c",
                include_str!("../../../../scripts/smoke-provider.py"),
                SMOKE_MODEL,
                SMOKE_RESPONSE,
            ])
            .stdout(Stdio::piped())
            .spawn()
    }

    pub(super) fn gateway(
        &self,
        bin: &Path,
        home: &Path,
        socket: &Path,
        provider_token: Option<OsString>,
    ) -> io::Result<AsyncChild> {
        let mut command = self.command(bin);
        command
            .arg("--home")
            .arg(home)
            .args(["--profile", "default", "gateway"])
            .arg(format!("--session-socket={}", socket.display()))
            .stderr(Stdio::piped());
        if let Some(token) = provider_token {
            command.env(PROVIDER_ENV, token);
        }
        command.spawn()
    }

    fn command(&self, bin: &Path) -> AsyncCommand {
        let mut command = AsyncCommand::new(bin);
        command
            .kill_on_drop(true)
            .env_clear()
            .env(
                "PATH",
                env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
            )
            .env("HOME", self.home)
            .env("XDG_RUNTIME_DIR", self.runtime_dir)
            .current_dir(self.workspace)
            .stdin(Stdio::null());
        command
    }
}

pub(super) struct SmokeServer(Child);

impl SmokeServer {
    pub(super) fn start(
        state: &Path,
        enrollment: &Path,
        port: u16,
        binaries: &Binaries,
    ) -> io::Result<Self> {
        Command::new(env::current_exe()?)
            .args(["serve", "--smoke", "--state"])
            .arg(state)
            .arg("--enrollment")
            .arg(enrollment)
            .arg("--port")
            .arg(port.to_string())
            .arg("--harw")
            .arg(&binaries.harw)
            .arg("--auth-hub")
            .arg(&binaries.auth_hub)
            .spawn()
            .map(Self)
    }

    pub(super) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.0.try_wait()
    }
}

impl Drop for SmokeServer {
    fn drop(&mut self) {
        if let Ok(Some(_)) = self.0.try_wait() {
            return;
        }
        if let Some(pid) = Pid::from_raw(self.0.id() as i32) {
            let _ = kill_process(pid, Signal::TERM);
        }
        for _ in 0..30 {
            if let Ok(Some(_)) = self.0.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
