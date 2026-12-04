use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use harw_fsutil::{OpenMode, open_beneath, open_dir_at, open_dir_nofollow, same_file_at};
use harw_types::dod_audit::{
    DEFENSE_AUDIT_DIR, DEFENSE_AUDIT_FILE, DefenseAudit, MAX_DEFENSE_AUDIT_BYTES,
};
use rustix::fs::{AtFlags, Mode, OFlags, fchmod, openat, renameat, unlinkat};

const ACCOUNT: &str = "harw-escalator";
const MAX_PASSWD_BYTES: u64 = 1024 * 1024;

/// Publish once while the installed Escalator journal is quiescent.
pub fn publish_quiescent() -> io::Result<()> {
    let installation = Installation::open()?;
    let state = open_dir_at(installation.state_parent.as_fd(), Path::new(ACCOUNT))?;
    let owner_lock = crate::journal::open_owner_lock(&state)?;
    AuditPublisher::attach(installation, &state, &owner_lock)?.publish_current()
}

/// Read-only audit publication for the installed Escalator journal owner.
///
/// Invoke publication from the owner thread after durable journal mutations
/// and startup recovery.
pub struct AuditPublisher<'owner> {
    installation: Installation,
    journal: crate::journal::Journal<'owner>,
    state: &'owner File,
}

impl<'owner> AuditPublisher<'owner> {
    /// Attach to the installed journal using the service's lock descriptor.
    /// Keep the existing owner lock alive throughout the session.
    pub fn attach_active_owner(
        state: &'owner File,
        owner_lock: &'owner File,
    ) -> io::Result<Self> {
        Self::attach(Installation::open()?, state, owner_lock)
    }

    fn attach(
        installation: Installation,
        state: &'owner File,
        owner_lock: &'owner File,
    ) -> io::Result<Self> {
        installation.confirm_paths(state)?;
        let journal = crate::journal::Journal::attach(state, owner_lock, installation.uid)?;
        Ok(Self {
            installation,
            journal,
            state,
        })
    }

    /// Publish the current durable journal. The private journal is only read.
    pub fn publish_current(&mut self) -> io::Result<()> {
        self.confirm_current()?;
        let initial_stamp = directory_stamp(self.state)?;
        let report = self.journal.snapshot()?;
        self.confirm_current()?;
        if directory_stamp(self.state)? != initial_stamp {
            return Err(io::Error::other("Escalator journal changed during audit publication"));
        }
        write_report(&self.installation.output, &report)
    }

    fn confirm_current(&self) -> io::Result<()> {
        self.installation.confirm_paths(self.state)?;
        self.journal.confirm_owner()
    }
}

struct Installation {
    uid: u32,
    root: File,
    var: File,
    state_parent: File,
    run: File,
    output_parent: File,
    output: File,
}

impl Installation {
    fn open() -> io::Result<Self> {
        let root = File::from(open_dir_nofollow(Path::new("/"))?);
        check_root(&root)?;
        let uid = rustix::process::geteuid().as_raw();
        if uid == 0 || uid != rustix::process::getuid().as_raw() || uid != installed_uid(&root)? {
            return Err(refused());
        }
        let var = root_dir(&root, "var")?;
        let state_parent = root_dir(&var, "lib")?;
        let run = root_dir(&root, "run")?;
        let output_parent = root_dir(&run, ACCOUNT)?;
        let output = open_dir_at(output_parent.as_fd(), output_leaf()?)?;
        Ok(Self { uid, root, var, state_parent, run, output_parent, output })
    }

    fn confirm_paths(&self, state: &File) -> io::Result<()> {
        for dir in [&self.root, &self.var, &self.state_parent, &self.run, &self.output_parent] {
            check_root(dir)?;
        }
        let meta = self.output.metadata()?;
        if meta.uid() != self.uid
            || meta.mode() & 0o7777 != 0o2750
            || !same_file_at(self.root.as_fd(), Path::new("var"), &self.var)?
            || !same_file_at(self.var.as_fd(), Path::new("lib"), &self.state_parent)?
            || !same_file_at(self.state_parent.as_fd(), Path::new(ACCOUNT), state)?
            || !same_file_at(self.root.as_fd(), Path::new("run"), &self.run)?
            || !same_file_at(self.run.as_fd(), Path::new(ACCOUNT), &self.output_parent)?
            || !same_file_at(self.output_parent.as_fd(), output_leaf()?, &self.output)?
        {
            return Err(refused());
        }
        Ok(())
    }
}

fn output_leaf() -> io::Result<&'static Path> {
    let leaf = Path::new(DEFENSE_AUDIT_DIR).file_name().ok_or_else(refused)?;
    Ok(Path::new(leaf))
}

fn directory_stamp(file: &File) -> io::Result<(i64, i64)> {
    let metadata = file.metadata()?;
    Ok((metadata.ctime(), metadata.ctime_nsec()))
}

fn check_root(dir: &File) -> io::Result<()> {
    let meta = dir.metadata()?;
    if meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err(refused());
    }
    Ok(())
}

fn root_dir(parent: &File, name: &str) -> io::Result<File> {
    let dir = open_dir_at(parent.as_fd(), Path::new(name))?;
    check_root(&dir)?;
    Ok(dir)
}

fn installed_uid(root: &File) -> io::Result<u32> {
    let etc = root_dir(root, "etc")?;
    let name = Path::new("passwd");
    let file = open_beneath(etc.as_fd(), name, OpenMode::read_only())?;
    check_root(&file)?;
    let mut passwd = String::new();
    file.take(MAX_PASSWD_BYTES + 1).read_to_string(&mut passwd)?;
    if passwd.len() as u64 > MAX_PASSWD_BYTES {
        return Err(refused());
    }
    let mut accounts = passwd.lines().filter_map(|line| line.strip_prefix("harw-escalator:"));
    let account = accounts.next().ok_or_else(refused)?;
    if accounts.next().is_some() {
        return Err(refused());
    }
    account.split(':').nth(1).and_then(|uid| uid.parse().ok()).ok_or_else(refused)
}

fn write_report(directory: &File, report: &DefenseAudit) -> io::Result<()> {
    let bytes = serde_json::to_vec(report)?;
    if !report.validate_at(report.written_unix) || bytes.len() as u64 > MAX_DEFENSE_AUDIT_BYTES {
        return Err(refused());
    }
    let temporary = ".outcomes.tmp";
    match unlinkat(directory, temporary, AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => (),
        Err(error) => return Err(error.into()),
    }
    let private = Mode::RUSR | Mode::WUSR;
    let mut file = File::from(openat(
        directory,
        temporary,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        private,
    )?);
    file.write_all(&bytes)?;
    let dir = directory.metadata()?;
    let meta = file.metadata()?;
    if meta.uid() != dir.uid() || meta.gid() != dir.gid() || meta.nlink() != 1 {
        return Err(refused());
    }
    fchmod(&file, private | Mode::RGRP)?;
    file.sync_all()?;
    renameat(directory, temporary, directory, DEFENSE_AUDIT_FILE)?;
    directory.sync_all()
}

fn refused() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "Escalator audit installation refused")
}
