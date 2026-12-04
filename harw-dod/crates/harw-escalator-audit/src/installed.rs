use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use harw_fsutil::{OpenMode, open_beneath, open_dir_at, open_dir_nofollow};
use harw_types::dod_audit::{
    DEFENSE_AUDIT_DIR, DEFENSE_AUDIT_FILE, DefenseAudit, MAX_DEFENSE_AUDIT_BYTES,
};
use rustix::fs::{AtFlags, Mode, OFlags, fchmod, openat, renameat, unlinkat};

const ACCOUNT: &str = "harw-escalator";
const MAX_PASSWD_BYTES: u64 = 1024 * 1024;

pub(super) fn publish() -> io::Result<()> {
    if std::env::args_os().len() != 1 {
        return Err(io::Error::other("usage: harw-escalator-audit"));
    }
    let root = File::from(open_dir_nofollow(Path::new("/"))?);
    check_root(&root)?;
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0 || uid != rustix::process::getuid().as_raw() || uid != installed_uid(&root)? {
        return Err(refused());
    }
    let var = root_dir(&root, "var")?;
    let var_lib = root_dir(&var, "lib")?;
    let state = open_dir_at(var_lib.as_fd(), Path::new(ACCOUNT))?;
    let journal = crate::journal::Journal::open(state, uid)?;
    let run = root_dir(&root, "run")?;
    let service = root_dir(&run, ACCOUNT)?;
    let leaf = Path::new(DEFENSE_AUDIT_DIR).file_name().ok_or_else(refused)?;
    let directory = open_dir_at(service.as_fd(), Path::new(leaf))?;
    let meta = directory.metadata()?;
    if meta.uid() != uid || meta.mode() & 0o7777 != 0o2750 {
        return Err(refused());
    }
    write_report(&directory, &journal.snapshot()?)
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
