#![cfg(target_os = "linux")]

use std::fs::{File, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use harw_job_exec::TerminalDirectoryIdentity;
use harw_protocol::operator_command::{CommandSpec, CommandState, ProfileInfo, Receipt, Refusal};
use harw_protocol::terminal::{TerminalBlock, TerminalErrorCode, TerminalSize, TerminalState};
use harw_terminal::operator_command::{OperatorCommandIdentity, OperatorCommandService};
use harw_terminal::{
    OwnerExecutionGate, TerminalAttachment, TerminalGrant, TerminalIdentity, TerminalOutput,
    TerminalService,
};
use harw_types::{DeviceId, NodeId, TenantId};
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const PROFILE: &str = "owner-root";

fn private_dir(path: &Path) -> io::Result<TerminalDirectoryIdentity> {
    std::fs::DirBuilder::new().mode(0o700).create(path)?;
    TerminalDirectoryIdentity::from_fd(File::open(path)?)
}

fn config(path: &Path, data: Value) -> TestResult<PathBuf> {
    std::fs::write(path, serde_json::to_vec(&data)?)?;
    std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
    Ok(path.into())
}

fn identity() -> TestResult<TerminalIdentity> {
    Ok(TerminalIdentity {
        tenant: TenantId::try_from_str("test-tenant")?,
        device: DeviceId::try_from_str("test-phone")?,
        peer_node: NodeId::try_from_str("test-phone-node")?,
        key_fingerprint: [17; 32],
        node: NodeId::try_from_str("test-gateway")?,
    })
}

fn command_identity(owner: &TerminalIdentity) -> OperatorCommandIdentity {
    OperatorCommandIdentity {
        tenant: owner.tenant.clone(),
        device: owner.device.clone(),
        peer_node: owner.peer_node.clone(),
        key_fingerprint: owner.key_fingerprint,
        node: owner.node.clone(),
    }
}

fn command_result<T>(result: Result<T, Refusal>) -> io::Result<T> {
    result.map_err(|code| io::Error::other(format!("owner host command refused: {code:?}")))
}

fn fixture_gate() -> Arc<OwnerExecutionGate> {
    Arc::new(OwnerExecutionGate::new(
        |decide| decide(),
        |release| release(),
    ))
}

fn eventually<T>(mut observe: impl FnMut() -> TestResult<Option<T>>) -> TestResult<T> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(result) = observe()? {
            return Ok(result);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("owner host test deadline elapsed").into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn startup_paths(
    base: &Path,
    capability: &str,
    owner: &TerminalIdentity,
) -> TestResult<(Value, Value)> {
    let socket = base.join("launcher.sock");
    let gateway_state = base.join("gateway");
    let launcher_state = base.join("launcher");
    let gateway_identity = private_dir(&gateway_state)?;
    let launcher_identity = private_dir(&launcher_state)?;
    let grant_file = config(
        &base.join("grants.json"),
        json!({
            "capability": capability,
            "execution_scope": "owner_host",
            "revision": 1,
            "grants": [TerminalGrant {
                identity: owner.clone(), profile: PROFILE.into(), expires_unix_secs: u64::MAX,
            }],
        }),
    )?;
    let gateway = json!({
        "execution_scope": "owner_host",
        "node": owner.node,
        "state_dir": gateway_state,
        "state_dir_identity": gateway_identity,
        "grant_file": grant_file,
    });
    let trampoline = std::env::var_os("HARW_OWNER_HOST_TEST_TRAMPOLINE").ok_or_else(|| {
        io::Error::other("set HARW_OWNER_HOST_TEST_TRAMPOLINE to the built harw-job-exec")
    })?;
    let launcher = json!({
        "execution_scope": "owner_host",
        "uid": 0,
        "gateway_uid": 0,
        "state_dir": launcher_state,
        "state_dir_identity": launcher_identity,
        "socket": socket,
        "trampoline": std::fs::canonicalize(trampoline)?,
    });
    Ok((gateway, launcher))
}

struct Sandbox {
    files: tempfile::TempDir,
    cgroups: PathBuf,
}

impl Sandbox {
    fn new() -> TestResult<Self> {
        assert_eq!(rustix::process::geteuid().as_raw(), 0);
        let parent = std::env::var_os("HARW_OWNER_HOST_TEST_DIR")
            .map(PathBuf::from)
            .ok_or_else(|| {
                io::Error::other(
                    "set HARW_OWNER_HOST_TEST_DIR to the controller-owned fixture directory",
                )
            })?;
        let valid_name = parent
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("harw-owner-native-fixture-"))
            .is_some_and(|nonce| !nonce.is_empty());
        let meta = parent.symlink_metadata()?;
        if parent.parent() != Some(Path::new("/root"))
            || !valid_name
            || parent.canonicalize()? != parent
            || !meta.is_dir()
            || meta.uid() != 0
            || meta.mode() & 0o777 != 0o700
        {
            return Err(io::Error::other("invalid Owner native fixture directory").into());
        }
        let files = tempfile::tempdir_in(parent)?;
        std::fs::set_permissions(files.path(), Permissions::from_mode(0o700))?;
        let base = std::env::var_os("HARW_OWNER_HOST_TEST_CGROUP_ROOT").ok_or_else(|| {
            io::Error::other("set HARW_OWNER_HOST_TEST_CGROUP_ROOT to a writable delegated cgroup")
        })?;
        let cgroups = PathBuf::from(base).join(format!("test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir(&cgroups)?;
        Ok(Self { files, cgroups })
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        // This fresh, unique subtree belongs solely to the fixture.
        let _ = std::fs::write(self.cgroups.join("cgroup.kill"), b"1");
        if let Ok(entries) = std::fs::read_dir(&self.cgroups) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_dir(entry.path());
            }
        }
        let _ = std::fs::remove_dir(&self.cgroups);
    }
}

/// Type one command line that ends the shell and return everything it printed.
fn run_to_exit(pty: &TerminalAttachment, command: &str) -> TestResult<String> {
    assert_eq!(
        pty.input(&TerminalBlock {
            offset: 0,
            bytes: command.as_bytes().to_vec()
        })?,
        command.len() as u64
    );
    let mut output = Vec::new();
    eventually(|| match pty.output(output.len() as u64)? {
        TerminalOutput::Pending => Ok(None),
        TerminalOutput::Block(block) => {
            output.extend(block.bytes);
            Ok(None)
        }
        TerminalOutput::State(status) => {
            assert_eq!(status.state, TerminalState::Exited);
            assert_eq!(status.exit_code, Some(0));
            Ok(Some(()))
        }
        TerminalOutput::Gap { .. } => {
            Err(io::Error::other("unexpected gap in short PTY output").into())
        }
    })?;
    Ok(String::from_utf8_lossy(&output).into_owned())
}

struct Supervisor(Child);

impl Supervisor {
    fn start(binary: &str, config: &Path) -> io::Result<Self> {
        Command::new(binary)
            .arg("--config")
            .arg(config)
            .spawn()
            .map(Self)
    }

    fn check(&mut self) -> TestResult {
        if let Some(status) = self.0.try_wait()? {
            return Err(io::Error::other(format!("owner host supervisor exited: {status}")).into());
        }
        Ok(())
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "requires root, matching harw-job-exec and a writable delegated cgroup v2 subtree"]
fn owner_host_terminal_uses_a_real_root_pty_and_leaves_host_files_intact() -> TestResult {
    let sandbox = Sandbox::new()?;
    let root = sandbox.files.path();
    let exact = identity()?;
    let (mut gateway, mut launcher) = startup_paths(root, "terminal", &exact)?;
    launcher["cgroup_root"] = json!(sandbox.cgroups);
    launcher["account"] = json!("root");
    launcher["program"] = json!("/usr/bin/bash");
    launcher["args"] = json!(["-i"]);
    launcher["probe_args"] = json!(["-c", "test \"$(id -u)\" = 0 && test \"$PWD\" = /root"]);
    gateway["profiles"] = json!([{
        "id": PROFILE, "account": "root", "launcher_uid": 0, "socket": launcher["socket"],
    }]);
    let launcher_config = config(&root.join("launcher.json"), launcher)?;
    let launcher_bin = env!("CARGO_BIN_EXE_harw-terminal-launcher");
    let mut child = Supervisor::start(launcher_bin, &launcher_config)?;
    let service = TerminalService::from_file(&config(&root.join("gateway.json"), gateway)?)?;
    assert!(service.requires_owner());
    let current = Arc::new(AtomicBool::new(true));
    let live_owner = Arc::clone(&current);
    let terminal = service.access_with_owner_gate(
        exact.clone(),
        Arc::new(move || live_owner.load(Ordering::Acquire)),
        fixture_gate(),
    )?;
    eventually(|| {
        child.check()?;
        Ok(terminal.ready().ok())
    })?;
    let wrong_key = TerminalIdentity {
        key_fingerprint: [18; 32],
        ..exact.clone()
    };
    assert!(service.access(wrong_key, Arc::new(|| true)).is_err());
    assert!(service.access(exact.clone(), Arc::new(|| false)).is_err());

    let target = root.join("pty-roundtrip");
    let request = "abcdefabcdefabcdefabcdefabcdefab";
    let size = TerminalSize { rows: 24, cols: 80 };
    let (pty, opened) = terminal.open(request, PROFILE, size)?;
    let pty = pty.ok_or_else(|| io::Error::other("fresh root open did not return a PTY"))?;
    let command = format!(
        "printf 'OWNER=%s:%s\\n' \"$(id -u)\" \"$(pwd)\"; printf '%s' roundtrip > '{}'; cat '{}'; exit\n",
        target.display(),
        target.display(),
    );
    assert!(run_to_exit(&pty, &command)?.contains("OWNER=0:/root"));
    assert_eq!(std::fs::read_to_string(&target)?, "roundtrip");
    let replay = terminal.open(request, PROFILE, size)?;
    assert!(replay.0.is_none());
    assert_eq!(replay.1.handle.id, opened.handle.id);

    let (running, _) = terminal.open("0123456789abcdef0123456789abcdef", PROFILE, size)?;
    let detached = running
        .ok_or_else(|| io::Error::other("missing second PTY"))?
        .detach()?;
    let (attached, reattached) = terminal.attach(&detached.handle, 0)?;
    assert!(reattached.handle.epoch > detached.handle.epoch);

    let project = root.join("project");
    let other = root.join("other");
    let gone = root.join("gone");
    let link = root.join("link");
    for folder in [&project, &other, &gone] {
        std::fs::create_dir(folder)?;
    }
    std::os::unix::fs::symlink(&project, &link)?;
    let folder_request = "00112233445566778899aabbccddeeff";
    let open_in = |request: &str, folder: &Path| {
        terminal.open_in(request, PROFILE, size, &folder.to_string_lossy())
    };
    let (pty, _) = open_in(folder_request, &project)?;
    let pty = pty.ok_or_else(|| io::Error::other("fresh folder open did not return a PTY"))?;
    let printed = run_to_exit(
        &pty,
        "printf 'START=%s HOME=%s\\n' \"$(pwd)\" \"$HOME\"; exit\n",
    )?;
    assert!(printed.contains(&format!("START={} HOME=/root", project.display())));
    assert!(open_in(folder_request, &project)?.0.is_none());
    assert_eq!(
        open_in(folder_request, &other).err(),
        Some(TerminalErrorCode::Invalid)
    );
    std::fs::remove_dir(&gone)?;
    for refused in [&root.join("missing"), &link, &gone] {
        // A refused folder leaves no receipt, so the request ID stays free.
        assert_eq!(
            open_in("ffeeddccbbaa99887766554433221100", refused).err(),
            Some(TerminalErrorCode::DirectoryUnavailable)
        );
    }

    current.store(false, Ordering::Release);
    assert!(attached.resize(size).is_err());
    assert_eq!(
        open_in("ffeeddccbbaa99887766554433221100", &project).err(),
        Some(TerminalErrorCode::Denied)
    );
    let leaf = sandbox
        .cgroups
        .join(format!("terminal-{}", reattached.handle.id));
    eventually(|| {
        let events = std::fs::read_to_string(leaf.join("cgroup.events"))?;
        Ok(events
            .lines()
            .any(|line| line == "populated 0")
            .then_some(()))
    })?;
    assert_eq!(std::fs::read_to_string(target)?, "roundtrip");

    drop(child);
    let mut child = Supervisor::start(launcher_bin, &launcher_config)?;
    let renewed = service.access_with_owner_gate(exact, Arc::new(|| true), fixture_gate())?;
    eventually(|| {
        child.check()?;
        Ok(renewed.ready().ok())
    })?;
    let gates = AtomicUsize::new(0);
    let refused =
        renewed.open_on_ingress("fedcbafedcbafedcbafedcbafedcbafe", PROFILE, size, &|| {
            gates.fetch_add(1, Ordering::AcqRel) == 0
        });
    assert!(matches!(refused, Err(TerminalErrorCode::Denied)));
    assert_eq!(gates.load(Ordering::Acquire), 2);
    assert_eq!(renewed.status(&opened.handle)?.state, TerminalState::Exited);
    Ok(())
}

#[test]
#[ignore = "requires root, matching harw-job-exec and a writable delegated cgroup v2 subtree"]
fn owner_host_command_executes_only_the_reviewed_root_profile() -> TestResult {
    let sandbox = Sandbox::new()?;
    let root = sandbox.files.path();
    let exact = identity()?;
    let (mut gateway, mut launcher) = startup_paths(root, "operator_command", &exact)?;
    let info = ProfileInfo {
        id: PROFILE.into(),
        account: "root".into(),
        cwd: "/root".into(),
        argv: vec!["/usr/bin/id".into()],
    };
    launcher["cgroup_root"] = json!(sandbox.cgroups);
    launcher["profile"] = json!(info);
    gateway["profiles"] = json!([{
        "info": info, "launcher_uid": 0, "socket": launcher["socket"],
    }]);
    let mut child = Supervisor::start(
        env!("CARGO_BIN_EXE_harw-operator-command-launcher"),
        &config(&root.join("launcher.json"), launcher)?,
    )?;
    let service = OperatorCommandService::from_file(&config(&root.join("gateway.json"), gateway)?)?;
    assert!(service.requires_owner());
    let wrong_device = TerminalIdentity {
        device: DeviceId::try_from_str("other-phone")?,
        ..exact.clone()
    };
    assert!(
        service
            .admit(command_identity(&wrong_device), Arc::new(|| true))
            .is_err()
    );
    assert!(
        service
            .admit(command_identity(&exact), Arc::new(|| false))
            .is_err()
    );
    let access = command_result(service.admit_with_owner_gate(
        command_identity(&exact),
        Arc::new(|| true),
        fixture_gate(),
    ))?;
    let ready = eventually(|| {
        child.check()?;
        let advertised = command_result(access.ready())?;
        Ok((!advertised.is_empty()).then_some(advertised))
    })?;
    assert_eq!(ready, vec![info.clone()]);
    let spec = CommandSpec {
        node: exact.node,
        profile: info.id,
        cwd: info.cwd,
        argv: info.argv,
    };
    let swapped = CommandSpec {
        argv: vec!["/usr/bin/pwd".into()],
        ..spec.clone()
    };
    let wrong_receipt = Receipt {
        request_id: "abcdefabcdefabcdefabcdefabcdefab".into(),
        digest: command_result(swapped.digest())?,
    };
    assert!(access.submit(swapped, wrong_receipt).is_err());
    let receipt = Receipt {
        request_id: "abcdefabcdefabcdefabcdefabcdefab".into(),
        digest: command_result(spec.digest())?,
    };
    let run = command_result(access.submit(spec.clone(), receipt.clone()))?
        .run
        .ok_or_else(|| io::Error::other("fresh root command did not start"))?;
    let mut stdout = Vec::new();
    eventually(|| {
        let progress = command_result(access.progress(&run, stdout.len() as u64, 0))?;
        if let Some(block) = progress.stdout {
            stdout.extend(block.bytes);
        }
        Ok(progress.status.state.is_final().then_some(()))
    })?;
    assert!(String::from_utf8_lossy(&stdout).contains("uid=0(root)"));
    let status = command_result(access.status(&receipt))?;
    assert_eq!(status.state, CommandState::Exited);
    assert_eq!(status.exit_code, Some(0));
    assert!(command_result(access.submit(spec, receipt))?.run.is_none());
    Ok(())
}
