//! Independently verify the installed Escalator projection for a DoD read.

use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use harw_fsutil::{OpenMode, open_beneath, open_dir_at, open_dir_nofollow, same_file_at};
use harw_types::dod_audit::{
    DEFENSE_AUDIT_DIR, DEFENSE_AUDIT_FILE, DefenseAudit, MAX_DEFENSE_AUDIT_BYTES, TimedHoldReadback,
};

const ACCOUNT: &str = "harw-escalator";
const MAX_PASSWD_BYTES: u64 = 1024 * 1024;

fn refused() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "DoD defense audit refused")
}

/// Read only the installed, bounded, dedicated Escalator projection.
pub fn checked_defense_audit(as_of_unix: i64) -> io::Result<DefenseAudit> {
    let report: DefenseAudit = serde_json::from_slice(&checked_projection(
        Path::new(DEFENSE_AUDIT_FILE),
        MAX_DEFENSE_AUDIT_BYTES,
    )?)?;
    if !report.validate_at(as_of_unix) {
        return Err(refused());
    }
    Ok(report)
}

pub(super) fn timed_hold(
    record: harw_types::ContentDigest,
    kid: u64,
    since: i64,
    at: i64,
) -> Option<TimedHoldReadback> {
    let slot = TimedHoldReadback::slot(record);
    let report: TimedHoldReadback =
        serde_json::from_slice(&checked_projection(Path::new(&slot), 512).ok()?).ok()?;
    report.current(record, kid, since, at).then_some(report)
}

fn checked_projection(name: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let root = File::from(open_dir_nofollow(Path::new("/"))?);
    check_root_directory(&root)?;
    let uid = installed_uid(&root, ACCOUNT)?;
    let audit_path = Path::new(DEFENSE_AUDIT_DIR);
    let run = open_dir_at(root.as_fd(), Path::new("run"))?;
    check_root_directory(&run)?;
    let service = open_dir_at(run.as_fd(), Path::new(ACCOUNT))?;
    check_root_directory(&service)?;
    let directory = open_dir_at(
        service.as_fd(),
        Path::new(audit_path.file_name().ok_or_else(refused)?),
    )?;
    let audit = read(&directory, uid, name, limit)?;
    if !same_file_at(root.as_fd(), Path::new("run"), &run)?
        || !same_file_at(run.as_fd(), Path::new(ACCOUNT), &service)?
        || !same_file_at(
            service.as_fd(),
            Path::new(audit_path.file_name().ok_or_else(refused)?),
            &directory,
        )?
        || installed_uid(&root, ACCOUNT)? != uid
    {
        return Err(refused());
    }
    Ok(audit)
}

fn check_root_directory(directory: &File) -> io::Result<()> {
    let meta = directory.metadata()?;
    if meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o022 == 0 {
        return Ok(());
    }
    Err(refused())
}

pub(super) fn installed_uid(root: &File, account: &str) -> io::Result<u32> {
    let etc = open_dir_at(root.as_fd(), Path::new("etc"))?;
    check_root_directory(&etc)?;
    let name = Path::new("passwd");
    let file = open_beneath(etc.as_fd(), name, OpenMode::read_only())?;
    let before = file.metadata()?;
    if !before.is_file()
        || before.uid() != 0
        || before.mode() & 0o022 != 0
        || before.len() > MAX_PASSWD_BYTES
    {
        return Err(refused());
    }
    let mut passwd = String::new();
    (&file)
        .take(MAX_PASSWD_BYTES + 1)
        .read_to_string(&mut passwd)?;
    if !still_current(&etc, name, &file, &before, passwd.len())?
        || !same_file_at(root.as_fd(), Path::new("etc"), &etc)?
    {
        return Err(refused());
    }
    let prefix = format!("{account}:");
    let mut records = passwd
        .lines()
        .filter_map(|line| line.strip_prefix(prefix.as_str()));
    let record = records.next().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "DoD service account is not installed",
        )
    })?;
    if records.next().is_some() {
        return Err(refused());
    }
    record
        .split(':')
        .nth(1)
        .and_then(|field| field.parse::<u32>().ok())
        .filter(|uid| *uid != 0)
        .ok_or_else(refused)
}

fn read(directory: &File, uid: u32, name: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let dir = directory.metadata()?;
    if dir.uid() != uid || dir.mode() & 0o7777 != 0o2750 {
        return Err(refused());
    }
    let file = open_beneath(directory.as_fd(), name, OpenMode::read_only())?;
    let before = file.metadata()?;
    if !before.is_file()
        || before.uid() != uid
        || before.gid() != dir.gid()
        || before.mode() & 0o7777 != 0o640
        || before.nlink() != 1
        || before.len() > limit
    {
        return Err(refused());
    }
    let mut bytes = Vec::new();
    (&file).take(limit + 1).read_to_end(&mut bytes)?;
    if !still_current(directory, name, &file, &before, bytes.len())?
        || (dir.ctime(), dir.ctime_nsec()) != directory_stamp(directory)?
    {
        return Err(refused());
    }
    Ok(bytes)
}

fn still_current(
    directory: &File,
    name: &Path,
    file: &File,
    before: &std::fs::Metadata,
    len: usize,
) -> io::Result<bool> {
    let after = file.metadata()?;
    Ok(len as u64 == before.len()
        && before.len() == after.len()
        && before.nlink() == after.nlink()
        && (before.ctime(), before.ctime_nsec()) == (after.ctime(), after.ctime_nsec())
        && same_file_at(directory.as_fd(), name, file)?)
}

fn directory_stamp(file: &File) -> io::Result<(i64, i64)> {
    let metadata = file.metadata()?;
    Ok((metadata.ctime(), metadata.ctime_nsec()))
}
