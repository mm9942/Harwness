use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use harw_job_core::ExitOutcome;
use harw_job_linux::{LinuxProcess, SignalKind};
use rustix::pty::{OpenptFlags, ioctl_tiocgptpeer, openpt, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};

use super::*;
use crate::TerminalTrace;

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
        let workspace = PathBuf::from(workspace);
        let identity = TerminalDirectoryIdentity::from_fd(File::open(&workspace)?)?;
        TerminalSetup {
            uid,
            supervisor_pid: std::process::id(),
            cgroup: TerminalCgroup {
                root: identity,
                leaf: identity,
                proc_path: "/test-only".into(),
            },
            workspace,
            workspace_identity: identity,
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

#[test]
fn terminal_placement_refuses_replaced_root_and_leaf_before_write() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("root");
    let name = "lease";
    let leaf = root.join(name);
    std::fs::create_dir_all(&leaf)?;
    let root_id = TerminalDirectoryIdentity::from_fd(File::open(&root)?)?;
    let leaf_id = TerminalDirectoryIdentity::from_fd(File::open(&leaf)?)?;
    let join = CgroupJoin {
        root: root.clone(),
        relative: name.into(),
        limits: Some(EnforcementState::Enforced),
    };
    let placement = TerminalCgroup {
        root: root_id,
        leaf: leaf_id,
        proc_path: "/test-only/lease".into(),
    };
    std::fs::rename(&leaf, root.join("displaced"))?;
    std::fs::create_dir(&leaf)?;
    let foreign = leaf.join("cgroup.procs");
    std::fs::write(&foreign, "foreign")?;
    assert!(placement.attach_self(&join).is_err());
    assert_eq!(std::fs::read_to_string(&foreign)?, "foreign");
    std::fs::rename(&root, dir.path().join("old-root"))?;
    std::fs::create_dir_all(&leaf)?;
    std::fs::write(&foreign, "foreign-root")?;
    assert!(placement.attach_self(&join).is_err());
    assert_eq!(std::fs::read_to_string(foreign)?, "foreign-root");
    Ok(())
}

#[test]
#[ignore = "requires non-root process and ptrace on its own child"]
fn kernel_commit_releases_only_a_successful_exec() -> Result<(), Box<dyn std::error::Error>> {
    assert_ne!(rustix::process::geteuid().as_raw(), 0);
    let dir = tempfile::tempdir()?;
    let marker = dir.path().join("start-marker");
    let spawn = |target: &str| -> Result<_, Box<dyn std::error::Error>> {
        let mut command = Command::new("/usr/bin/bash");
        command.args(["--noprofile", "--norc", "-c", "printf R; read -r go; exec \"$1\" --noprofile --norc -c 'printf started > \"$1\"' fixture \"$2\"", "prepare", target])
            .arg(&marker).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        let (child, io) = LinuxProcess::spawn(&mut command)?;
        let child = TestChild(child);
        let mut ready = [0];
        io.stdout
            .ok_or_else(|| std::io::Error::other("missing test readiness pipe"))?
            .read_exact(&mut ready)?;
        assert_eq!(ready, [b'R']);
        // Unlike a production trampoline, this shell cannot request TRACEME
        // itself. Attach to this exact child blocked on a private stdin pipe.
        let pid = i32::try_from(child.0.pid())?;
        nix::sys::ptrace::attach(nix::unistd::Pid::from_raw(pid))?;
        let trace = TerminalTrace::wait_prepared(&child.0, Duration::from_secs(2))?;
        let input = io
            .stdin
            .ok_or_else(|| std::io::Error::other("missing test input pipe"))?;
        Ok((child, trace, input))
    };
    let (mut child, trace, mut input) = spawn("/usr/bin/bash")?;
    input.write_all(b"go\n")?;
    child.0.signal(SignalKind::Kill)?;
    assert!(matches!(
        child.0.wait_timeout(Duration::from_secs(2))?,
        Some(ExitOutcome::Signaled { .. })
    ));
    drop(trace);
    assert!(!marker.exists());

    let (mut child, trace, mut input) = spawn("/dev/null")?;
    input.write_all(b"go\n")?;
    assert!(trace.confirm_exec(Duration::from_secs(1)).is_err());
    assert!(child.0.wait_timeout(Duration::from_secs(2))?.is_some());
    assert!(!marker.exists());

    let (mut child, trace, mut input) = spawn("/usr/bin/bash")?;
    input.write_all(b"go\n")?;
    assert!(!marker.exists());
    trace.confirm_exec(Duration::from_secs(1))?;
    assert!(!marker.exists());
    trace.release()?;
    assert_eq!(
        child.0.wait_timeout(Duration::from_secs(2))?,
        Some(ExitOutcome::Exited(0))
    );
    assert_eq!(std::fs::read(marker)?, b"started");
    Ok(())
}

#[test]
fn a_chosen_start_folder_must_still_be_the_pinned_link_free_directory() -> io::Result<()> {
    use std::os::unix::fs::symlink;

    // Only opened descriptors are passed in, because the working directory of
    // the test process is shared by all its threads.
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let parent = base.join("parent");
    let project = parent.join("project");
    let other = base.join("other");
    std::fs::create_dir_all(&project)?;
    std::fs::create_dir(&other)?;
    let cwd = File::open(&project)?;
    let pinned = TerminalDirectoryIdentity::from_fd(&cwd)?;
    let check = |path: &Path| verify_start_directory(path, pinned, &cwd, path);
    check(&project)?;
    assert!(verify_start_directory(&project, pinned, File::open(&other)?, &project).is_err());
    assert!(verify_start_directory(&project, pinned, &cwd, &other).is_err());

    symlink(&parent, base.join("linked"))?;
    let refused = check(&base.join("linked/project")).expect_err("linked parent accepted");
    assert!(!refused.to_string().contains("project"));

    let moved = parent.join("moved");
    std::fs::rename(&project, &moved)?;
    symlink(&moved, &project)?;
    assert!(check(&project).is_err());
    std::fs::remove_file(&project)?;
    std::fs::create_dir(&project)?;
    let refused = check(&project).expect_err("replaced folder accepted");
    assert_eq!(refused.to_string(), "owner host start folder changed");
    std::fs::remove_dir(&project)?;
    assert!(check(&project).is_err());
    std::fs::rename(&moved, &project)?;
    check(&project)
}

fn owner_host_setup(stdio: OwnerHostStdio) -> OwnerHostSetup {
    let identity = TerminalDirectoryIdentity {
        device: 1,
        inode: 2,
    };
    OwnerHostSetup {
        supervisor_pid: 1,
        cgroup: TerminalCgroup {
            root: identity,
            leaf: identity,
            proc_path: "/test-only/lease".into(),
        },
        cwd_identity: identity,
        stdio,
        directory: None,
    }
}

#[test]
fn only_an_owner_terminal_plan_may_name_a_start_folder() {
    let plan = ExecPlanV1::new("/usr/bin/bash").with_cgroup(CgroupJoin {
        root: "/sys/fs/cgroup/test-only".into(),
        relative: "lease".into(),
        limits: None,
    });
    let with_folder = |stdio, path: &str, inode| {
        let mut setup = owner_host_setup(stdio);
        setup.directory = Some((path.into(), TerminalDirectoryIdentity { device: 1, inode }));
        setup.validate(&plan)
    };
    for stdio in [OwnerHostStdio::Pty, OwnerHostStdio::Pipes] {
        assert!(owner_host_setup(stdio).validate(&plan).is_ok());
    }
    assert!(with_folder(OwnerHostStdio::Pty, "/srv/project", 3).is_ok());
    assert!(with_folder(OwnerHostStdio::Pipes, "/srv/project", 3).is_err());
    assert!(with_folder(OwnerHostStdio::Pty, "srv/project", 3).is_err());
    assert!(with_folder(OwnerHostStdio::Pty, "/srv/project", 0).is_err());
}

#[test]
fn an_ordinary_owner_plan_keeps_its_earlier_json() -> serde_json::Result<()> {
    let mut setup = owner_host_setup(OwnerHostStdio::Pty);
    let ordinary = serde_json::to_value(&setup)?;
    assert!(ordinary.get("directory").is_none());
    assert_eq!(serde_json::from_value::<OwnerHostSetup>(ordinary)?, setup);
    setup.directory = Some(("/srv/project".into(), setup.cwd_identity));
    let chosen = serde_json::to_value(&setup)?;
    assert_eq!(serde_json::from_value::<OwnerHostSetup>(chosen)?, setup);
    Ok(())
}
