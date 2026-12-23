//! Additional controls for the fixed terminal and command launchers.

use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, fstat, open, openat, openat2};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};

use harw_job_core::{EnforcementState, SandboxRequirement};
use landlock::{
    ABI, Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
    RulesetCreatedAttr, RulesetStatus, Scope,
};
use serde::{Deserialize, Serialize};

use crate::{CgroupJoin, CgroupMembership, ExecError, ExecPlanV1};

/// The exact directory pinned by the terminal launcher in this boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalDirectoryIdentity {
    pub device: u64,
    pub inode: u64,
}

impl TerminalDirectoryIdentity {
    pub fn from_fd(fd: impl AsFd) -> io::Result<Self> {
        let meta = fstat(fd)?;
        Ok(Self {
            device: meta.st_dev as u64,
            inode: meta.st_ino as u64,
        })
    }
}

/// Pinned delegated root and lease leaf, plus the observed membership path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalCgroup {
    pub root: TerminalDirectoryIdentity,
    pub leaf: TerminalDirectoryIdentity,
    pub proc_path: PathBuf,
}

/// The fixed limits written and read back for each terminal lease.
pub const TERMINAL_CGROUP_LIMITS: [(&str, &str); 3] = [
    ("memory.max", "536870912"),
    ("cpu.max", "100000 100000"),
    ("pids.max", "64"),
];

impl TerminalCgroup {
    pub(crate) fn attach_self(&self, join: &CgroupJoin) -> Result<(), ExecError> {
        self.attach_pinned(join, &TERMINAL_CGROUP_LIMITS)
            .map_err(|error| ExecError::Cgroup {
                message: error.to_string(),
            })
    }

    pub(crate) fn attach_owner_host(&self, join: &CgroupJoin) -> Result<(), ExecError> {
        self.attach_pinned(join, &[])
            .map_err(|error| ExecError::Cgroup {
                message: error.to_string(),
            })
    }

    fn attach_pinned(&self, join: &CgroupJoin, limits: &[(&str, &str)]) -> io::Result<()> {
        let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let root = open(&join.root, directory, Mode::empty())?;
        if TerminalDirectoryIdentity::from_fd(&root)? != self.root {
            return Err(io::Error::other("terminal delegated root identity changed"));
        }
        let leaf = openat(&root, &join.relative, directory, Mode::empty())?;
        if TerminalDirectoryIdentity::from_fd(&leaf)? != self.leaf {
            return Err(io::Error::other("terminal cgroup identity changed"));
        }
        let procfile = |flags| {
            openat(
                &leaf,
                "cgroup.procs",
                flags | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
            )
        };
        File::from(procfile(OFlags::WRONLY)?).write_all(b"0")?;
        let mut pids = String::new();
        File::from(procfile(OFlags::RDONLY)?)
            .take(4096)
            .read_to_string(&mut pids)?;
        let own = std::process::id().to_string();
        if !pids.lines().any(|pid| pid == own) {
            return Err(io::Error::other(
                "terminal pid did not join the pinned cgroup",
            ));
        }
        for &(name, expected) in limits {
            let fd = openat(
                &leaf,
                name,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
            )?;
            let mut value = String::new();
            File::from(fd).take(128).read_to_string(&mut value)?;
            if value.trim() != expected {
                return Err(io::Error::other("terminal cgroup limit changed"));
            }
        }
        let mut membership = String::new();
        File::open(crate::PROC_SELF_CGROUP)?
            .take(8192)
            .read_to_string(&mut membership)?;
        crate::CgroupVerify {
            expected_proc_path: self.proc_path.clone(),
            limits: join.limits,
        }
        .check(&membership)
        .map_err(io::Error::other)
    }
}

/// Enabled only by the standalone terminal launcher. This plan stays private.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalSetup {
    pub uid: u32,
    pub supervisor_pid: u32,
    pub cgroup: TerminalCgroup,
    pub workspace: PathBuf,
    pub workspace_identity: TerminalDirectoryIdentity,
}

fn refused(error: impl std::fmt::Display) -> ExecError {
    ExecError::Sandbox {
        message: error.to_string(),
    }
}

impl TerminalSetup {
    pub(crate) fn validate(&self, plan: &ExecPlanV1) -> Result<(), ExecError> {
        if self.uid == 0
            || self.supervisor_pid == 0
            || self.cgroup.root.inode == 0
            || self.cgroup.leaf.inode == 0
            || !plan.program.is_absolute()
            || !self.workspace.is_absolute()
            || self.workspace == Path::new("/")
            || !matches!(&plan.cgroup, Some(CgroupMembership::Attach(join))
                if join.limits == Some(EnforcementState::Enforced))
            || plan.sandbox.is_some()
        {
            return Err(ExecError::InvalidPlan {
                reason: "invalid contained terminal plan".into(),
            });
        }
        Ok(())
    }

    pub(crate) fn apply(&self) -> Result<(), ExecError> {
        verify_account(self.uid)?;
        verify_stdio_isolation()?;
        apply_pty()?;
        self.contain()
    }

    fn contain(&self) -> Result<(), ExecError> {
        const ABI_VERSION: ABI = ABI::V6;
        let work = self.workspace.canonicalize().map_err(refused)?;
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let work_directory = open(&work, flags, Mode::empty()).map_err(refused)?;
        let cwd = open(".", flags, Mode::empty()).map_err(refused)?;
        let metadata = fstat(&work_directory).map_err(refused)?;
        if metadata.st_uid != self.uid
            || metadata.st_mode & 0o077 != 0
            || TerminalDirectoryIdentity::from_fd(&work_directory).map_err(refused)?
                != self.workspace_identity
            || TerminalDirectoryIdentity::from_fd(&cwd).map_err(refused)? != self.workspace_identity
            || work != self.workspace
            || std::env::current_dir().map_err(refused)? != work
            || [
                "/proc", "/sys", "/dev", "/run", "/usr", "/etc", "/var", "/root",
            ]
            .iter()
            .any(|root| work.starts_with(root))
        {
            return Err(refused("unsafe terminal workspace"));
        }
        let mut rules = Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_all(ABI_VERSION))
            .map_err(refused)?
            .scope(Scope::from_all(ABI_VERSION))
            .map_err(refused)?
            .create()
            .map_err(refused)?;
        let work_access = AccessFs::from_read(ABI_VERSION)
            | AccessFs::from_write(ABI_VERSION)
            | AccessFs::Execute;
        let exe_access = AccessFs::from_read(ABI_VERSION) | AccessFs::Execute;
        rules = rules
            .add_rule(PathBeneath::new(work_directory, work_access))
            .map_err(refused)?;
        // Distribution-managed code and terminfo, plus exact passive runtime files.
        for path in ["/usr", "/bin", "/lib", "/lib64"] {
            if Path::new(path).exists() {
                rules = rules
                    .add_rule(PathBeneath::new(
                        PathFd::new(path).map_err(refused)?,
                        exe_access,
                    ))
                    .map_err(refused)?;
            }
        }
        for path in [
            "/etc/ld.so.cache",
            "/etc/localtime",
            "/etc/nsswitch.conf",
            "/etc/passwd",
            "/etc/group",
            "/etc/inputrc",
            "/dev/urandom",
        ] {
            if Path::new(path).exists() {
                rules = rules
                    .add_rule(PathBeneath::new(
                        PathFd::new(path).map_err(refused)?,
                        AccessFs::ReadFile,
                    ))
                    .map_err(refused)?;
            }
        }
        for path in ["/dev/tty", "/dev/null"] {
            let access = AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::IoctlDev;
            rules = rules
                .add_rule(PathBeneath::new(
                    PathFd::new(path).map_err(refused)?,
                    access,
                ))
                .map_err(refused)?;
        }
        rustix::thread::set_no_new_privs(true).map_err(refused)?;
        if harw_job_linux::capabilities::drop_capabilities(&[], true).map_err(refused)?
            != EnforcementState::Enforced
        {
            return Err(refused("terminal capabilities were not dropped"));
        }
        let status = rules.restrict_self().map_err(refused)?;
        if status.ruleset != RulesetStatus::FullyEnforced || !status.no_new_privs {
            return Err(refused("terminal Landlock isolation was not enforced"));
        }
        apply_syscall_filter()
    }
}

/// Containment for a fixed noninteractive command. No PTY setup is allowed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OperatorCommandSetup(pub TerminalSetup);

impl OperatorCommandSetup {
    pub(crate) fn validate(&self, plan: &ExecPlanV1) -> Result<(), ExecError> {
        if plan.terminal.is_some() {
            return Err(ExecError::InvalidPlan {
                reason: "operator command and terminal setup are mutually exclusive".into(),
            });
        }
        self.0.validate(plan)
    }

    pub(crate) fn apply(&self) -> Result<(), ExecError> {
        verify_account(self.0.uid)?;
        verify_stdio_isolation()?;
        apply_command_stdio()?;
        self.0.contain()
    }
}

pub const OWNER_HOST_CWD: &str = "/root";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerHostStdio {
    Pty,
    Pipes,
}

/// A separate private plan for root host execution with verified process custody.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerHostSetup {
    pub supervisor_pid: u32,
    pub cgroup: TerminalCgroup,
    pub cwd_identity: TerminalDirectoryIdentity,
    pub stdio: OwnerHostStdio,
    /// The start folder that the owner chose, pinned by the launcher. Absent
    /// means [`OWNER_HOST_CWD`]. An ordinary start omits the field, so an older
    /// trampoline still accepts its plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<(PathBuf, TerminalDirectoryIdentity)>,
}

impl OwnerHostSetup {
    pub(crate) fn validate(&self, plan: &ExecPlanV1) -> Result<(), ExecError> {
        if self.supervisor_pid == 0
            || self.cgroup.root.inode == 0
            || self.cgroup.leaf.inode == 0
            || self.cwd_identity.inode == 0
            || !plan.program.is_absolute()
            || !matches!(&plan.cgroup, Some(CgroupMembership::Attach(join))
                if join.limits.is_none() && join.root.starts_with("/sys/fs/cgroup")
                    && join.root != Path::new("/sys/fs/cgroup"))
            || plan.terminal.is_some()
            || plan.operator_command.is_some()
            || plan.sandbox.is_some()
            || plan.sandbox_requirement != SandboxRequirement::None
            || !plan.rlimits.is_empty()
            || plan.process_count.is_some()
            // Fixed commands never run in a chosen folder.
            || self.directory.as_ref().is_some_and(|(path, identity)| {
                !path.is_absolute() || identity.inode == 0 || self.stdio != OwnerHostStdio::Pty
            })
        {
            return Err(ExecError::InvalidPlan {
                reason: "invalid owner host execution plan".into(),
            });
        }
        Ok(())
    }

    pub(crate) fn apply(&self) -> Result<(), ExecError> {
        let uids = nix::unistd::getresuid().map_err(refused)?;
        let gids = nix::unistd::getresgid().map_err(refused)?;
        if [uids.real, uids.effective, uids.saved]
            .iter()
            .any(|uid| uid.as_raw() != 0)
            || [gids.real, gids.effective, gids.saved]
                .iter()
                .any(|gid| gid.as_raw() != 0)
        {
            return Err(refused("owner host process requires the root account"));
        }
        let status = std::fs::read_to_string("/proc/self/status").map_err(refused)?;
        if !status.lines().any(|line| {
            line.strip_prefix("NoNewPrivs:")
                .is_some_and(|value| value.trim() == "0")
        }) {
            return Err(refused("owner host process inherited no_new_privs"));
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        if let Some((path, identity)) = &self.directory {
            let cwd = open(".", flags, Mode::empty()).map_err(refused)?;
            let current = std::env::current_dir().map_err(refused)?;
            verify_start_directory(path, *identity, &cwd, &current).map_err(refused)?;
        } else {
            let root = open(OWNER_HOST_CWD, flags, Mode::empty()).map_err(refused)?;
            let cwd = open(".", flags, Mode::empty()).map_err(refused)?;
            let metadata = fstat(&root).map_err(refused)?;
            if metadata.st_uid != 0
                || metadata.st_mode & 0o077 != 0
                || TerminalDirectoryIdentity::from_fd(&root).map_err(refused)? != self.cwd_identity
                || TerminalDirectoryIdentity::from_fd(&cwd).map_err(refused)? != self.cwd_identity
                || std::env::current_dir().map_err(refused)? != Path::new(OWNER_HOST_CWD)
            {
                return Err(refused("owner host working directory changed"));
            }
        }
        verify_stdio_isolation()?;
        match self.stdio {
            OwnerHostStdio::Pty => apply_pty(),
            OwnerHostStdio::Pipes => apply_command_stdio(),
        }
    }
}

/// Prove that this process stands in the folder the launcher pinned and that
/// its link-free name still leads there. Owner and mode are deliberately not
/// restricted: this is a root shell, and the owner may choose any user's project.
fn verify_start_directory(
    path: &Path,
    expected: TerminalDirectoryIdentity,
    cwd: impl AsFd,
    current: &Path,
) -> io::Result<()> {
    let named = openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?;
    if TerminalDirectoryIdentity::from_fd(&named)? != expected
        || TerminalDirectoryIdentity::from_fd(cwd)? != expected
        || current != path
    {
        return Err(io::Error::other("owner host start folder changed"));
    }
    Ok(())
}

fn apply_pty() -> Result<(), ExecError> {
    let stdin = std::io::stdin();
    let session = rustix::process::setsid().map_err(refused)?;
    rustix::process::ioctl_tiocsctty(&stdin).map_err(refused)?;
    rustix::termios::tcsetpgrp(&stdin, session).map_err(refused)?;
    if rustix::termios::tcgetsid(&stdin).map_err(refused)? != session
        || rustix::termios::tcgetpgrp(&stdin).map_err(refused)? != session
    {
        return Err(refused(
            "could not establish terminal session and foreground group",
        ));
    }
    Ok(())
}

fn apply_command_stdio() -> Result<(), ExecError> {
    let stdin = fstat(std::io::stdin()).map_err(refused)?;
    let stdout = fstat(std::io::stdout()).map_err(refused)?;
    let stderr = fstat(std::io::stderr()).map_err(refused)?;
    let null = rustix::fs::stat("/dev/null").map_err(refused)?;
    let kind = rustix::fs::FileType::from_raw_mode;
    if kind(stdin.st_mode) != rustix::fs::FileType::CharacterDevice
        || stdin.st_rdev != null.st_rdev
        || kind(stdout.st_mode) != rustix::fs::FileType::Fifo
        || kind(stderr.st_mode) != rustix::fs::FileType::Fifo
        || (stdout.st_dev, stdout.st_ino) == (stderr.st_dev, stderr.st_ino)
    {
        return Err(refused(
            "operator command stdio must be null and two distinct pipes",
        ));
    }
    rustix::process::setsid().map_err(refused)?;
    Ok(())
}

fn verify_account(uid: u32) -> Result<(), ExecError> {
    let identity = nix::unistd::getresuid().map_err(refused)?;
    let groups = nix::unistd::getresgid().map_err(refused)?;
    if uid == 0
        || [identity.real, identity.effective, identity.saved]
            .iter()
            .any(|actual| actual.as_raw() != uid)
        || [groups.real, groups.effective, groups.saved]
            .iter()
            .any(|gid| gid.as_raw() == 0)
        || nix::unistd::getgroups()
            .map_err(refused)?
            .iter()
            .any(|gid| gid.as_raw() == 0)
    {
        return Err(refused(
            "contained process must use its configured unprivileged account",
        ));
    }
    Ok(())
}

// The single-threaded trampoline runs before the untrusted exec. Any
// non-CLOEXEC descriptor beyond stdio was not part of this launch contract.
fn verify_stdio_isolation() -> Result<(), ExecError> {
    for (count, entry) in std::fs::read_dir("/proc/self/fd")
        .map_err(refused)?
        .enumerate()
    {
        if count >= 1024 {
            return Err(refused("terminal descriptor inventory is oversized"));
        }
        let fd = entry.map_err(refused)?.file_name();
        let Some(number) = fd.to_str().and_then(|fd| fd.parse::<u32>().ok()) else {
            return Err(refused("invalid terminal descriptor inventory"));
        };
        if number <= 2 {
            continue;
        }
        let info =
            std::fs::read_to_string(format!("/proc/self/fdinfo/{number}")).map_err(refused)?;
        let flags = info
            .lines()
            .find_map(|line| line.strip_prefix("flags:\t"))
            .and_then(|flags| u32::from_str_radix(flags, 8).ok());
        if !flags.is_some_and(|flags| flags & libc::O_CLOEXEC.unsigned_abs() != 0) {
            return Err(refused(
                "non-stdio descriptor inherited by terminal trampoline",
            ));
        }
    }
    Ok(())
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn apply_syscall_filter() -> Result<(), ExecError> {
    Err(refused(
        "terminal syscall policy is unsupported on this architecture",
    ))
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn apply_syscall_filter() -> Result<(), ExecError> {
    use libc::*;
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
        SeccompRule, TargetArch,
    };

    let arch = TargetArch::try_from(std::env::consts::ARCH).map_err(refused)?;
    if !matches!(arch, TargetArch::x86_64 | TargetArch::aarch64) {
        return Err(refused(
            "terminal syscall policy is unsupported on this architecture",
        ));
    }
    // Unknown syscalls and compatibility ABIs cannot fall through. This
    // includes socket, io_uring, namespace control, metadata changes and IPC
    // that Landlock does not mediate. ENOSYS permits normal libc fallbacks.
    let allowed = [
        SYS_read,
        SYS_write,
        SYS_readv,
        SYS_writev,
        SYS_pread64,
        SYS_pwrite64,
        SYS_close,
        SYS_openat,
        SYS_openat2,
        SYS_lseek,
        SYS_dup,
        SYS_dup3,
        SYS_fstat,
        SYS_statx,
        SYS_newfstatat,
        SYS_statfs,
        SYS_fstatfs,
        SYS_getdents64,
        SYS_readlinkat,
        SYS_faccessat,
        SYS_faccessat2,
        SYS_getcwd,
        SYS_chdir,
        SYS_fchdir,
        SYS_umask,
        SYS_mkdirat,
        SYS_unlinkat,
        SYS_renameat2,
        SYS_linkat,
        SYS_symlinkat,
        SYS_ftruncate,
        SYS_truncate,
        SYS_fadvise64,
        SYS_fsync,
        SYS_fdatasync,
        SYS_flock,
        SYS_copy_file_range,
        SYS_sendfile,
        SYS_mmap,
        SYS_munmap,
        SYS_mprotect,
        SYS_mremap,
        SYS_madvise,
        SYS_brk,
        SYS_getrandom,
        SYS_getpid,
        SYS_getppid,
        SYS_gettid,
        SYS_getuid,
        SYS_geteuid,
        SYS_getgid,
        SYS_getegid,
        SYS_getgroups,
        SYS_getresuid,
        SYS_getresgid,
        SYS_getpgid,
        SYS_getsid,
        SYS_setpgid,
        SYS_setsid,
        SYS_umask,
        SYS_execve,
        SYS_execveat,
        SYS_wait4,
        SYS_waitid,
        SYS_exit,
        SYS_exit_group,
        SYS_kill,
        SYS_tkill,
        SYS_tgkill,
        SYS_rt_sigaction,
        SYS_rt_sigprocmask,
        SYS_rt_sigreturn,
        SYS_rt_sigpending,
        SYS_rt_sigtimedwait,
        SYS_rt_sigsuspend,
        SYS_sigaltstack,
        SYS_signalfd4,
        SYS_set_tid_address,
        SYS_set_robust_list,
        SYS_rseq,
        SYS_futex,
        SYS_futex_waitv,
        SYS_membarrier,
        SYS_sched_yield,
        SYS_getcpu,
        SYS_clock_gettime,
        SYS_clock_getres,
        SYS_clock_nanosleep,
        SYS_nanosleep,
        SYS_gettimeofday,
        SYS_getitimer,
        SYS_setitimer,
        SYS_times,
        SYS_getrusage,
        SYS_uname,
        SYS_sysinfo,
        SYS_pipe2,
        SYS_socketpair,
        SYS_ppoll,
        SYS_pselect6,
        SYS_eventfd2,
        SYS_epoll_create1,
        SYS_epoll_ctl,
        SYS_epoll_pwait,
        SYS_epoll_pwait2,
        SYS_timerfd_create,
        SYS_timerfd_settime,
        SYS_timerfd_gettime,
    ];
    let mut rules: BTreeMap<_, Vec<_>> = allowed
        .into_iter()
        .map(|number| (number, Vec::new()))
        .collect();
    #[cfg(target_arch = "x86_64")]
    for number in [
        SYS_open,
        SYS_stat,
        SYS_lstat,
        SYS_readlink,
        SYS_access,
        SYS_arch_prctl,
        SYS_fork,
        SYS_vfork,
        SYS_dup2,
        SYS_poll,
        SYS_select,
        SYS_read,
        SYS_getrlimit,
        SYS_getpgrp,
        SYS_pipe,
        SYS_mkdir,
        SYS_unlink,
        SYS_rmdir,
        SYS_rename,
        SYS_renameat,
        SYS_link,
        SYS_symlink,
        SYS_alarm,
        SYS_epoll_wait,
    ] {
        rules.insert(number, Vec::new());
    }
    let constrain = |arg, value| {
        SeccompCondition::new(arg, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, value)
            .and_then(|condition| SeccompRule::new(vec![condition]))
            .map_err(refused)
    };
    rules.insert(SYS_prlimit64, vec![constrain(0, 0)?]);
    let tty_ops = [
        TCGETS, TCSETS, TCSETSW, TCSETSF, TIOCGWINSZ, TIOCSWINSZ, TIOCGPGRP, TIOCSPGRP, TIOCGSID,
        FIONREAD, FIONBIO, TIOCOUTQ, TCSBRK, TCXONC, TCFLSH,
    ];
    rules.insert(
        SYS_ioctl,
        tty_ops
            .into_iter()
            .map(|op| constrain(1, op as u64))
            .collect::<Result<_, _>>()?,
    );
    let fd_ops = [
        F_DUPFD,
        F_DUPFD_CLOEXEC,
        F_GETFD,
        F_SETFD,
        F_GETFL,
        F_SETFL,
        F_GETLK,
        F_SETLK,
        F_SETLKW,
        F_OFD_GETLK,
        F_OFD_SETLK,
        F_OFD_SETLKW,
    ];
    rules.insert(
        SYS_fcntl,
        fd_ops
            .into_iter()
            .map(|op| constrain(1, op as u64))
            .collect::<Result<_, _>>()?,
    );
    let namespaces = (CLONE_NEWCGROUP
        | CLONE_NEWIPC
        | CLONE_NEWNET
        | CLONE_NEWNS
        | CLONE_NEWPID
        | CLONE_NEWUSER
        | CLONE_NEWUTS) as u64;
    rules.insert(
        SYS_clone,
        vec![
            SeccompRule::new(vec![
                SeccompCondition::new(
                    0,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::MaskedEq(namespaces),
                    0,
                )
                .map_err(refused)?,
            ])
            .map_err(refused)?,
        ],
    );
    let program: BpfProgram = SeccompFilter::new(
        rules,
        SeccompAction::Errno(ENOSYS.unsigned_abs()),
        SeccompAction::Allow,
        arch,
    )
    .and_then(TryInto::try_into)
    .map_err(refused)?;
    seccompiler::apply_filter(&program).map_err(refused)
}

#[cfg(test)]
mod tests;
