use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use harw_job_core::ExitOutcome;
use harw_job_linux::{LinuxProcess, SignalKind};
use rustix::pty::{OpenptFlags, ioctl_tiocgptpeer, openpt, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};

use super::*;

const CHILD: &str = "HARW_PTY_ISOLATED_TEST_CHILD";
const EXACT: &str = "terminal::tests::kernel_pty_and_child_isolation";
const WORK: &str = "HARW_PTY_ISOLATED_TEST_WORK";

/// The test child installs the real PTY/session, Landlock and seccomp controls
/// under a non-root identity. Delegated cgroup behavior is a separate VM gate.
#[test]
#[ignore = "requires non-root process, Landlock V6, seccomp and /dev/ptmx"]
fn kernel_pty_and_child_isolation() -> Result<(), Box<dyn std::error::Error>> {
    let uid = rustix::process::geteuid().as_raw();
    assert_ne!(uid, 0, "run the isolated test as an unprivileged user");
    if std::env::var_os(CHILD).is_some() {
        let workspace =
            std::env::var_os(WORK).ok_or_else(|| io::Error::other("missing test workspace"))?;
        TerminalSetup {
            uid,
            cgroup_kernel_id: 1,
            workspace: workspace.into(),
        }
        .apply()?;
        let error = Command::new("/usr/bin/bash")
            .args([
                "--noprofile",
                "--norc",
                "-c",
                r#"
            [ -t 0 ] && [ -t 1 ] || exit 20
            if : > "$HARW_PTY_SECRET"; then exit 21; fi
            if read -r _ < "$HARW_PTY_SECRET"; then exit 26; fi
            if : > "$HARW_PTY_SIBLING"; then exit 22; fi
            if kill -CONT "$HARW_PTY_SUPERVISOR"; then exit 23; fi
            if read -r _ < /proc/self/status; then exit 24; fi
            if (echo network >"/dev/tcp/127.0.0.1/$HARW_PTY_PORT") 2>/dev/null; then exit 25; fi
            trap 'printf "WINCH "; stty size' WINCH
            trap 'printf "INTERRUPTED\n"' INT
            printf '\033[?1049hTTY_READY\n\033[?1049l'
            while true; do
                IFS= read -r line
                code=$?
                if [ "$code" -eq 1 ]; then printf 'CANONICAL_EOF\n'; exit 0; fi
                if [ "$code" -eq 0 ]; then printf 'HEARD=%s\n' "$line"; fi
            done
        "#,
            ])
            .exec();
        return Err(error.into());
    }
    let dir = tempfile::tempdir()?;
    let work = dir.path().join("work");
    std::fs::DirBuilder::new().mode(0o700).create(&work)?;
    let secret = dir.path().join("supervisor");
    std::fs::write(&secret, b"protected")?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    let master = openpt(flags)?;
    unlockpt(&master)?;
    let slave = ioctl_tiocgptpeer(&master, flags)?;
    let sibling = openpt(flags)?;
    unlockpt(&sibling)?;
    let _sibling_slave = ioctl_tiocgptpeer(&sibling, flags)?;
    let sibling_name = rustix::pty::ptsname(&sibling, Vec::new())?;
    let sibling_path: &std::ffi::OsStr =
        std::os::unix::ffi::OsStrExt::from_bytes(sibling_name.as_bytes());
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--exact", EXACT, "--include-ignored", "--nocapture"])
        .current_dir(&work)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "xterm-256color")
        .env(CHILD, "1")
        .env(WORK, &work)
        .env("HARW_PTY_SECRET", &secret)
        .env("HARW_PTY_SIBLING", sibling_path)
        .env("HARW_PTY_SUPERVISOR", std::process::id().to_string())
        .env("HARW_PTY_PORT", listener.local_addr()?.port().to_string())
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    let (child, _) = LinuxProcess::spawn(&mut command)?;
    drop(command);
    let mut child = TestChild(child);
    rustix::fs::fcntl_setfl(
        &master,
        rustix::fs::fcntl_getfl(&master)? | rustix::fs::OFlags::NONBLOCK,
    )?;
    let mut master = std::fs::File::from(master);
    let mut observed = Vec::new();
    until(
        &mut master,
        &mut observed,
        b"\x1b[?1049hTTY_READY\r\n\x1b[?1049l",
    )?;
    tcsetwinsize(
        &master,
        Winsize {
            ws_row: 37,
            ws_col: 111,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )?;
    // Bash defers the WINCH trap while its canonical read is pending.
    master.write_all(b"test input\n")?;
    until(&mut master, &mut observed, b"WINCH 37 111")?;
    until(&mut master, &mut observed, b"HEARD=test input")?;
    master.write_all(&[3])?;
    until(&mut master, &mut observed, b"INTERRUPTED")?;
    master.write_all(&[4])?;
    until(&mut master, &mut observed, b"CANONICAL_EOF")?;
    assert_eq!(
        child.0.wait_timeout(Duration::from_secs(2))?,
        Some(ExitOutcome::Exited(0))
    );
    assert_eq!(std::fs::read(secret)?, b"protected");
    Ok(())
}

struct TestChild(LinuxProcess);
impl Drop for TestChild {
    fn drop(&mut self) {
        let _ = self.0.signal(SignalKind::Kill);
        let _ = self.0.wait_timeout(Duration::from_secs(2));
    }
}

fn until(master: &mut std::fs::File, bytes: &mut Vec<u8>, marker: &[u8]) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut buffer = [0; 4096];
    while Instant::now() < deadline && bytes.len() < 64 * 1024 {
        match master.read(&mut buffer) {
            Ok(size) => bytes.extend_from_slice(&buffer[..size]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => {
                return Err(io::Error::other(format!(
                    "PTY closed before {}: {error}: {}",
                    String::from_utf8_lossy(marker),
                    String::from_utf8_lossy(&bytes)
                )));
            }
        }
        if bytes.windows(marker.len()).any(|window| window == marker) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err(io::Error::other(format!(
        "missing PTY test marker {}: {}",
        String::from_utf8_lossy(marker),
        String::from_utf8_lossy(&bytes)
    )))
}
