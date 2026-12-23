//! Confinement for the VM-only metadata probe. Attach watches and connect
//! the push socket first. An empty Landlock allowlist denies file access
//! even under the watches. Revalidation only needs O_PATH directory handles.
//! Any failure is terminal, including one after a restriction took effect.

use std::{io, path::PathBuf};

use rustix::{process, thread};

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "metadata sandbox unavailable",
    )
}

fn ids_match(status: &str, key: &str, expected: u32) -> bool {
    let Some(line) = status.lines().find_map(|line| line.strip_prefix(key)) else {
        return false;
    };
    let mut ids = line.split_ascii_whitespace();
    expected != 0
        && (0..4).all(|_| ids.next().and_then(|id| id.parse().ok()) == Some(expected))
        && ids.next().is_none()
}

/// Check real, effective, saved and filesystem IDs, supplementary groups
/// and kernel capability sets before setup and again before confinement.
/// Ambient capabilities are a subset of both permitted and inheritable.
pub(super) fn unprivileged() -> io::Result<()> {
    use std::io::Read as _;

    if !cfg!(any(target_arch = "aarch64", target_arch = "x86_64")) {
        return Err(denied());
    }
    let uid = process::getuid();
    let gid = process::getgid();
    let caps = thread::capabilities(None)?;
    if uid.is_root()
        || gid.is_root()
        || process::geteuid() != uid
        || process::getegid() != gid
        || process::getgroups()?.iter().any(|group| group.is_root())
        || !caps.effective.is_empty()
        || !caps.permitted.is_empty()
        || !caps.inheritable.is_empty()
    {
        return Err(denied());
    }

    let file = std::fs::File::open("/proc/thread-self/status")?;
    if rustix::fs::fstatfs(&file)?.f_type != rustix::fs::PROC_SUPER_MAGIC {
        return Err(denied());
    }
    let mut status = String::new();
    file.take(65_537).read_to_string(&mut status)?;
    if status.len() > 65_536
        || !ids_match(&status, "Uid:", uid.as_raw())
        || !ids_match(&status, "Gid:", gid.as_raw())
    {
        return Err(denied());
    }
    Ok(())
}

pub(super) fn confine(paths: &[PathBuf]) -> io::Result<()> {
    unprivileged()?;
    // Landlock applies to the calling thread. Production has one thread
    // and no permission to create another after installation.
    let mut tasks = std::fs::read_dir("/proc/self/task")?;
    tasks.next().transpose()?.ok_or_else(denied)?;
    if tasks.next().is_some() {
        return Err(denied());
    }
    drop(tasks);
    install(paths, Mode::Probe)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Probe,
    #[cfg(test)]
    VmChild,
}

/// Only called in the explicitly admitted, disposable VM subprocess.
/// Leave libtest's supervisor thread alone. Never confine the parent.
#[cfg(test)]
pub(super) fn confine_test(paths: &[PathBuf]) -> io::Result<()> {
    unprivileged()?;
    install(paths, Mode::VmChild)
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
fn install(_: &[PathBuf], _: Mode) -> io::Result<()> {
    Err(denied())
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
use native::install;

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
mod native {
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::FileTypeExt as _;
    use std::path::Path;

    use landlock::{
        ABI, Access, AccessFs, AccessNet, CompatLevel, Compatible, Ruleset, RulesetAttr,
        RulesetStatus,
    };
    use rustix::fs::OFlags;
    use seccompiler::{
        BackendError, BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition,
        SeccompFilter, SeccompRule, TargetArch,
    };

    use super::{Mode, PathBuf, denied, io};

    const ABI_REQUIRED: ABI = ABI::V5;
    const MAX_ROOTS: usize = 32;
    const DENY: SeccompAction = SeccompAction::Errno(libc::EACCES.unsigned_abs());
    type Rules = BTreeMap<i64, Vec<SeccompRule>>;

    #[derive(Default)]
    struct Descriptors {
        inotify: Option<u32>,
        sink: Option<u32>,
        input: bool,
        output: Vec<u32>,
    }

    // Only the single preconnected socket can transmit. No operation can
    // replace it, acquire another socket, or add a new watch after setup.
    fn descriptors(mode: Mode) -> io::Result<Descriptors> {
        const FDS: &str = "/proc/self/fd";
        if rustix::fs::statfs(FDS)?.f_type != rustix::fs::PROC_SUPER_MAGIC {
            return Err(denied());
        }
        let mut fds = Descriptors::default();
        for (index, entry) in fs::read_dir(FDS)?.enumerate() {
            if index >= MAX_ROOTS + 16 {
                return Err(denied());
            }
            let entry = entry?;
            let fd = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
                .ok_or_else(denied)?;
            let kind = fs::metadata(entry.path())?.file_type();
            if fd < 3 {
                // In particular, never grant access to redirected regular files.
                if fd == 0 {
                    fds.input = mode != Mode::Probe && (kind.is_fifo() || kind.is_socket());
                } else if kind.is_fifo() || (mode != Mode::Probe && kind.is_socket()) {
                    fds.output.push(fd);
                }
            } else if kind.is_socket() {
                if fds.sink.replace(fd).is_some() {
                    return Err(denied());
                }
            } else if !kind.is_dir()
                && (fs::read_link(entry.path())? != Path::new("anon_inode:inotify")
                    || fds.inotify.replace(fd).is_some())
            {
                return Err(denied());
            }
        }
        if mode == Mode::Probe && fds.sink.is_none() {
            return Err(denied());
        }
        Ok(fds)
    }

    fn eq(index: u8, value: u32) -> Result<SeccompCondition, BackendError> {
        SeccompCondition::new(
            index,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::Eq,
            value.into(),
        )
    }

    fn masked(index: u8, mask: u32, value: u32) -> Result<SeccompCondition, BackendError> {
        SeccompCondition::new(
            index,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::MaskedEq(mask.into()),
            value.into(),
        )
    }

    fn rules(fds: &Descriptors) -> io::Result<Rules> {
        let inotify = fds.inotify.ok_or_else(denied)?;
        compile_rules(fds, inotify).map_err(|_| denied())
    }

    fn compile_rules(fds: &Descriptors, inotify: u32) -> Result<Rules, BackendError> {
        let mut rules = Rules::new();
        for nr in [
            libc::SYS_exit,
            libc::SYS_exit_group,
            libc::SYS_close,
            libc::SYS_brk,
            libc::SYS_munmap,
            libc::SYS_mremap,
            libc::SYS_madvise,
            libc::SYS_futex,
            libc::SYS_sched_yield,
            libc::SYS_restart_syscall,
            libc::SYS_rt_sigreturn,
            libc::SYS_rt_sigprocmask,
            libc::SYS_sigaltstack,
            libc::SYS_getpid,
            libc::SYS_gettid,
            libc::SYS_getrandom,
            libc::SYS_clock_gettime,
            libc::SYS_clock_nanosleep,
            libc::SYS_nanosleep,
            libc::SYS_fstat,
            libc::SYS_newfstatat,
            libc::SYS_statx,
        ] {
            rules.insert(nr, Vec::new());
        }

        // seccompiler treats an empty rule vector as unconditional access.
        // Leave the syscall absent whenever no descriptor is eligible.
        for fd in [Some(inotify), fds.input.then_some(0)]
            .into_iter()
            .flatten()
        {
            rules
                .entry(libc::SYS_read)
                .or_default()
                .push(SeccompRule::new(vec![eq(0, fd)?])?);
        }
        for &fd in &fds.output {
            rules
                .entry(libc::SYS_write)
                .or_default()
                .push(SeccompRule::new(vec![eq(0, fd)?])?);
        }
        if let Some(fd) = fds.sink {
            rules.insert(
                libc::SYS_sendto,
                vec![SeccompRule::new(vec![
                    eq(0, fd)?,
                    eq(3, (libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL).unsigned_abs())?,
                    SeccompCondition::new(4, SeccompCmpArgLen::Qword, SeccompCmpOp::Eq, 0)?,
                    eq(5, 0)?,
                ])?],
            );
        }
        rules.insert(
            libc::SYS_fcntl,
            vec![SeccompRule::new(vec![
                eq(0, inotify)?,
                eq(1, libc::F_GETFL.unsigned_abs())?,
            ])?],
        );

        // rustix adds O_LARGEFILE on the raw Linux syscall backend.
        let directory = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        rules.insert(
            libc::SYS_openat,
            vec![SeccompRule::new(vec![masked(
                2,
                !OFlags::LARGEFILE.bits(),
                directory.bits(),
            )?])?],
        );
        // Allocations cannot map file contents or request executable memory.
        let no_exec = masked(2, libc::PROT_EXEC.unsigned_abs(), 0)?;
        rules.insert(
            libc::SYS_mmap,
            vec![SeccompRule::new(vec![
                no_exec.clone(),
                masked(
                    3,
                    (libc::MAP_ANONYMOUS | libc::MAP_PRIVATE | libc::MAP_SHARED).unsigned_abs(),
                    (libc::MAP_ANONYMOUS | libc::MAP_PRIVATE).unsigned_abs(),
                )?,
            ])?],
        );
        rules.insert(libc::SYS_mprotect, vec![SeccompRule::new(vec![no_exec])?]);
        Ok(rules)
    }

    fn program(fds: &Descriptors) -> io::Result<BpfProgram> {
        let arch = TargetArch::try_from(std::env::consts::ARCH).map_err(|_| denied())?;
        let filter = SeccompFilter::new(rules(fds)?, DENY, SeccompAction::Allow, arch)
            .map_err(|_| denied())?;
        BpfProgram::try_from(filter).map_err(|_| denied())
    }

    fn validate_roots(paths: &[PathBuf]) -> io::Result<()> {
        if !(1..=MAX_ROOTS).contains(&paths.len())
            || !paths.iter().all(|p| {
                p.to_str()
                    .is_some_and(harw_dod_config::is_valid_probe_fs_root)
            })
        {
            return Err(denied());
        }
        Ok(())
    }

    pub(super) fn install(paths: &[PathBuf], mode: Mode) -> io::Result<()> {
        validate_roots(paths)?;
        let filter = program(&descriptors(mode)?)?;
        // An empty allowlist denies even access under the watched roots.
        let status = Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_all(ABI_REQUIRED))
            .and_then(|rules| rules.handle_access(AccessNet::from_all(ABI_REQUIRED)))
            .and_then(|rules| rules.create())
            .and_then(|rules| rules.restrict_self())
            .map_err(|_| denied())?;
        if !status.no_new_privs || status.ruleset != RulesetStatus::FullyEnforced {
            return Err(denied());
        }
        match mode {
            Mode::Probe => seccompiler::apply_filter_all_threads(&filter),
            #[cfg(test)]
            Mode::VmChild => seccompiler::apply_filter(&filter),
        }
        .map_err(|_| denied())
    }

    // Compile and inspect the policy without installing it on a test runner.
    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn rejects_root_saved_ids_and_malformed_credentials() {
            use super::super::ids_match;
            assert!(ids_match("Uid:\t42 42 42 42\n", "Uid:", 42));
            assert!(!ids_match("Gid:\t0 0 0 0\n", "Gid:", 0));
            for bad in [
                "42 42 0 42",
                "42 42 42 0",
                "42 42",
                "42 42 42 42 42",
                "x 42 42 42",
            ] {
                assert!(!ids_match(&format!("Uid: {bad}"), "Uid:", 42));
            }
        }

        #[test]
        fn never_grants_filesystem_access_for_watch_roots() {
            assert!(validate_roots(&[]).is_err());
            assert!(validate_roots(&vec![PathBuf::from("/run/fixture"); MAX_ROOTS + 1]).is_err());
            for invalid in ["/", "relative", "/run/../etc"] {
                assert!(validate_roots(&[PathBuf::from(invalid)]).is_err());
            }
            assert!(validate_roots(&[PathBuf::from("/run/fixture")]).is_ok());
            let handled = AccessFs::from_all(ABI_REQUIRED);
            for access in [
                AccessFs::ReadFile,
                AccessFs::ReadDir,
                AccessFs::Execute,
                AccessFs::WriteFile,
                AccessFs::Truncate,
                AccessFs::MakeReg,
                AccessFs::IoctlDev,
            ] {
                assert!(handled.contains(access));
            }
            let net = AccessNet::from_all(ABI_REQUIRED);
            assert!(net.contains(AccessNet::BindTcp));
            assert!(net.contains(AccessNet::ConnectTcp));
        }

        #[test]
        fn no_blanket_descriptor_access_or_new_sources() -> io::Result<()> {
            assert!(rules(&Descriptors::default()).is_err());
            let mut fds = Descriptors {
                inotify: Some(5),
                ..Default::default()
            };
            let minimal = rules(&fds)?;
            assert!(!minimal.contains_key(&libc::SYS_sendto));
            assert!(!minimal.contains_key(&libc::SYS_write));
            fds.output.push(2);
            fds.sink = Some(6);
            let enabled = rules(&fds)?;
            assert_eq!(DENY, SeccompAction::Errno(libc::EACCES.unsigned_abs()));
            for nr in [
                libc::SYS_read,
                libc::SYS_write,
                libc::SYS_sendto,
                libc::SYS_openat,
                libc::SYS_fcntl,
                libc::SYS_mmap,
                libc::SYS_mprotect,
            ] {
                assert!(enabled.get(&nr).is_some_and(|rules| rules.len() == 1));
            }
            for nr in [
                libc::SYS_socket,
                libc::SYS_connect,
                libc::SYS_sendmsg,
                libc::SYS_inotify_add_watch,
                libc::SYS_inotify_init1,
                libc::SYS_execve,
                libc::SYS_execveat,
                libc::SYS_clone,
                libc::SYS_dup3,
                libc::SYS_openat2,
                libc::SYS_getdents64,
                libc::SYS_truncate,
                libc::SYS_ftruncate,
                libc::SYS_io_uring_setup,
                libc::SYS_ptrace,
                libc::SYS_unshare,
            ] {
                assert!(!enabled.contains_key(&nr));
            }
            assert!(!program(&fds)?.is_empty());
            Ok(())
        }
    }
}
