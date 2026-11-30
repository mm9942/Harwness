//! Additional controls for the fixed, unprivileged terminal launcher.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use harw_job_core::EnforcementState;
use landlock::{
    ABI, Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
    RulesetCreatedAttr, RulesetStatus, Scope,
};
use serde::{Deserialize, Serialize};

use crate::{CgroupMembership, ExecError, ExecPlanV1};

/// Enabled only by the standalone terminal launcher. This plan stays private.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalSetup {
    pub uid: u32,
    pub cgroup_kernel_id: u64,
    pub workspace: PathBuf,
}

fn refused(error: impl std::fmt::Display) -> ExecError {
    ExecError::Sandbox {
        message: error.to_string(),
    }
}

impl TerminalSetup {
    pub(crate) fn validate(&self, plan: &ExecPlanV1) -> Result<(), ExecError> {
        if self.uid == 0
            || self.cgroup_kernel_id == 0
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
        let identity = nix::unistd::getresuid().map_err(refused)?;
        let groups = nix::unistd::getresgid().map_err(refused)?;
        if self.uid == 0
            || [identity.real, identity.effective, identity.saved]
                .iter()
                .any(|uid| uid.as_raw() != self.uid)
            || [groups.real, groups.effective, groups.saved]
                .iter()
                .any(|gid| gid.as_raw() == 0)
            || nix::unistd::getgroups()
                .map_err(refused)?
                .iter()
                .any(|gid| gid.as_raw() == 0)
        {
            return Err(refused("terminal must use its fixed unprivileged account"));
        }
        verify_stdio_isolation()?;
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
        self.contain()
    }

    fn contain(&self) -> Result<(), ExecError> {
        const ABI_VERSION: ABI = ABI::V6;
        let work = self.workspace.canonicalize().map_err(refused)?;
        let metadata = work.metadata().map_err(refused)?;
        if !metadata.is_dir()
            || metadata.uid() != self.uid
            || metadata.mode() & 0o077 != 0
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
            .add_rule(PathBeneath::new(
                PathFd::new(work).map_err(refused)?,
                work_access,
            ))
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
