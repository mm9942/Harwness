//! Sealed disposable Debian guest only. A root writer and a separately
//! executed unprivileged observer synchronize over inherited standard I/O.

use super::{reader, roots::Roots, sandbox};
use harw_dod_signals::EventKind;
use harw_types::SensorId;
use rustix::{
    fs::{AtFlags, CWD, FileType, inotify, statat},
    io::Errno,
    process::{self, Resource, Rlimit},
};
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt, chown},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

const TEST: &str = "metadata::vm::disposable_root_write_is_metadata_only";
const OBSERVER: u32 = 63180;
const PREFIX: &str = "harw-pr180-fs-";
const FD_LIMIT: u64 = 64;
const ARMED: u8 = 0x1e;
const CLOSED: u8 = 0x1d;
const VERIFIED: u8 = 0x1f;

fn require(condition: bool, failure: &'static str) -> io::Result<()> {
    if condition {
        Ok(())
    } else {
        Err(io::Error::other(failure))
    }
}

fn guest() -> io::Result<()> {
    require(super::guarded_boot()?, "missing guest guard")?;
    require(
        fs::read_to_string("/etc/debian_version")?.starts_with("13")
            && fs::read_to_string("/sys/class/dmi/id/product_name")?.trim()
                == "HarwPR180-Disposable"
            && fs::read_to_string("/proc/1/comm")?.trim() == "systemd",
        "wrong guest",
    )?;
    let mut interfaces = fs::read_dir("/sys/class/net")?;
    require(
        interfaces
            .next()
            .transpose()?
            .is_some_and(|entry| entry.file_name() == "lo")
            && interfaces.next().is_none(),
        "unexpected network interface",
    )?;
    for path in ["/dev/vsock", "/dev/virtio-ports", "/dev/kvm"] {
        require(!Path::new(path).try_exists()?, "unexpected host bridge")?;
    }
    let mut run_tmpfs = false;
    for row in fs::read_to_string("/proc/self/mountinfo")?.lines() {
        let (fields, info) = row
            .split_once(" - ")
            .ok_or_else(|| io::Error::other("mount format"))?;
        let mount = fields.split_ascii_whitespace().nth(4);
        let local = match info.split_ascii_whitespace().next() {
            Some("ext4") => mount == Some("/"),
            Some("tmpfs") => {
                run_tmpfs |= mount == Some("/run");
                true
            }
            Some(
                "rootfs" | "ramfs" | "proc" | "sysfs" | "devtmpfs" | "devpts" | "securityfs"
                | "cgroup2" | "pstore" | "configfs" | "tracefs" | "debugfs" | "mqueue"
                | "hugetlbfs" | "bpf" | "binfmt_misc" | "autofs" | "fusectl" | "efivarfs",
            ) => true,
            _ => false,
        };
        require(local && mount.is_some(), "unexpected guest mount")?;
    }
    let run = fs::symlink_metadata("/run")?;
    require(
        run_tmpfs && run.is_dir() && run.uid() == 0 && run.mode() & 0o022 == 0,
        "invalid guest scratch",
    )
}

fn fixture(path: &Path, mode: u32) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(b"x")?;
    file.set_permissions(Permissions::from_mode(mode))
}

fn write_after_ready(pipe: &mut UnixStream, target: &Path) -> io::Result<()> {
    // Libtest can print a short ASCII header before the observer runs.
    // Consume neither arbitrary output nor a second test's result.
    let mut byte = [0];
    for _ in 0..256 {
        pipe.read_exact(&mut byte)?;
        if byte == [ARMED] {
            let mut file = OpenOptions::new().write(true).open(target)?;
            file.write_all(b"y")?;
            drop(file);
            pipe.write_all(&[CLOSED])?;
            pipe.read_exact(&mut byte)?;
            return require(byte == [VERIFIED], "metadata verification failed");
        }
    }
    Err(io::Error::other("missing observer handshake"))
}

fn parent() -> io::Result<()> {
    require(process::geteuid().is_root(), "guest root required")?;
    for name in ["net", "mnt", "pid", "cgroup"] {
        let own = fs::metadata(format!("/proc/self/ns/{name}"))?;
        let init = fs::metadata(format!("/proc/1/ns/{name}"))?;
        require(
            (own.dev(), own.ino()) == (init.dev(), init.ino()),
            "unexpected namespace",
        )?;
    }
    let dir = tempfile::Builder::new().prefix(PREFIX).tempdir_in("/run")?;
    let target = dir.path().join("target");
    fixture(&target, 0o600)?;
    fixture(&dir.path().join("canary"), 0o644)?;
    // Only the observer's group may list and enter the watch root.
    chown(dir.path(), None, Some(OBSERVER))?;
    fs::set_permissions(dir.path(), Permissions::from_mode(0o750))?;
    let (mut writer, observer) = UnixStream::pair()?;
    for end in [&writer, &observer] {
        end.set_read_timeout(Some(Duration::from_secs(30)))?;
        end.set_write_timeout(Some(Duration::from_secs(30)))?;
    }
    // CommandExt::uid also clears supplementary groups. Verify in the child.
    let mut child = Command::new(std::env::current_exe()?)
        .env_clear()
        .current_dir(dir.path())
        .args(["--ignored", "--exact", TEST, "--test-threads=1", "--quiet"])
        .gid(OBSERVER)
        .uid(OBSERVER)
        .stdin(Stdio::from(OwnedFd::from(observer.try_clone()?)))
        .stdout(Stdio::from(OwnedFd::from(observer)))
        .stderr(Stdio::null())
        .spawn()?;
    let result = write_after_ready(&mut writer, &target);
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    result?;
    require(status.success(), "observer failed")?;
    dir.close()?;
    eprintln!("HARW_PR180_FS_METADATA_ONLY_OK");
    Ok(())
}

// Bound every possible allocation in the observer before attaching. Reject
// preexisting high descriptors because lowering the limit cannot close them.
fn bound_descriptors() -> io::Result<()> {
    process::setrlimit(
        Resource::Nofile,
        Rlimit {
            current: Some(FD_LIMIT),
            maximum: Some(FD_LIMIT),
        },
    )?;
    for entry in fs::read_dir("/proc/self/fd")? {
        require(
            entry?
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u64>().ok())
                .is_some_and(|n| n < FD_LIMIT),
            "unexpected inherited descriptor",
        )?;
    }
    Ok(())
}

// fstatat remains available after confinement. Check the descriptor targets,
// including any O_PATH handles. No regular file may be retained.
fn check_descriptors(watch: &OwnedFd, root: &fs::Metadata) -> io::Result<()> {
    let mut count = 0;
    for n in 0..FD_LIMIT {
        let stat = match statat(CWD, format!("/proc/self/fd/{n}"), AtFlags::empty()) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => continue,
            Err(error) => return Err(error.into()),
        };
        let kind = FileType::from_raw_mode(stat.st_mode);
        let expected = match n {
            0 | 1 => kind == FileType::Socket,
            2 => kind == FileType::CharacterDevice,
            _ if n == watch.as_raw_fd() as u64 => kind != FileType::RegularFile,
            _ => {
                kind == FileType::Directory
                    && (stat.st_dev, stat.st_ino) == (root.dev(), root.ino())
            }
        };
        require(expected, "unexpected file descriptor")?;
        count += 1;
    }
    require(count == 5, "incomplete descriptor check")
}

fn denied(path: &Path) -> io::Result<()> {
    require(
        File::open(path).is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied),
        "expected permission denial",
    )
}

fn observer() -> io::Result<()> {
    sandbox::unprivileged()?;
    require(
        process::getuid().as_raw() == OBSERVER
            && process::geteuid().as_raw() == OBSERVER
            && process::getgid().as_raw() == OBSERVER
            && process::getegid().as_raw() == OBSERVER
            && process::getgroups()?.is_empty(),
        "unexpected observer credentials",
    )?;
    let root = std::env::current_dir()?;
    let dir = fs::symlink_metadata(&root)?;
    require(
        root.parent() == Some(Path::new("/run"))
            && root
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(PREFIX))
            && dir.is_dir()
            && dir.uid() == 0
            && dir.gid() == OBSERVER
            && dir.mode() & 0o7777 == 0o750,
        "unexpected watch root",
    )?;
    let target = root.join("target");
    let canary = root.join("canary");
    for (path, mode) in [(&target, 0o600), (&canary, 0o644)] {
        let file = fs::symlink_metadata(path)?;
        require(
            file.is_file()
                && file.uid() == 0
                && file.nlink() == 1
                && file.mode() & 0o7777 == mode
                && file.len() == 1,
            "unexpected fixture",
        )?;
    }
    denied(&target)?;
    let mut byte = [0];
    File::open(&canary)?.read_exact(&mut byte)?;
    require(byte == *b"x", "canary unavailable")?;
    bound_descriptors()?;
    let paths = [root];
    let watch = inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC)?;
    let roots = Roots::attach(&watch, &paths)?;
    let sensor = SensorId::from_str("fsmon-0");
    check_descriptors(&watch, &dir)?;
    // Libtest may retain a waiting supervisor. Apply confinement only to
    // this observer thread and admit the test's standard-input handshake.
    let threads = fs::read_dir("/proc/self/task")?
        .collect::<io::Result<Vec<_>>>()?
        .len();
    require((1..=2).contains(&threads), "unexpected observer threads")?;
    sandbox::confine_test(&paths)?;
    denied(&target)?;
    denied(&canary)?;
    require(
        reader::poll(&watch, &roots, &sensor)?.is_empty(),
        "unexpected initial event",
    )?;
    check_descriptors(&watch, &dir)?;
    require(
        rustix::io::write(io::stdout(), &[ARMED])? == 1,
        "observer synchronization",
    )?;
    require(
        rustix::io::read(io::stdin(), &mut byte[..])? == 1 && byte == [CLOSED],
        "writer synchronization",
    )?;
    let events = reader::poll(&watch, &roots, &sensor)?;
    require(
        matches!(events.as_slice(), [event] if event.sensor == sensor
        && event.actor.is_none()
        && matches!(&event.kind, EventKind::FileWrite { path } if Path::new(path) == target)),
        "unexpected metadata",
    )?;
    require(
        reader::poll(&watch, &roots, &sensor)?.is_empty(),
        "unexpected duplicate event",
    )?;
    check_descriptors(&watch, &dir)?;
    denied(&target)?;
    denied(&canary)?;
    require(
        rustix::io::write(io::stdout(), &[VERIFIED])? == 1,
        "observer completion",
    )
}

#[test]
#[ignore = "requires the isolated PR180 Debian filesystem VM and guest root"]
fn disposable_root_write_is_metadata_only() -> io::Result<()> {
    guest()?;
    if process::getuid().is_root() {
        parent()
    } else {
        observer()
    }
}
