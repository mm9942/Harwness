//! Read-only view of the Warden's own native network rule observation.
//!
//! The Escalator never asks for a readback and never changes one. A missing,
//! stale or foreign observation means unknown, never "not isolated".

use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use harw_dod_warden::containment::current_boot_id;
use harw_dod_warden_proto::CgroupTarget;
use harw_fsutil::{OpenMode, open_beneath, open_dir_at, open_dir_nofollow, same_file_at};
use harw_types::ContentDigest;
use harw_types::dod_audit::NetworkReadback;
use jiff::Timestamp;

use super::{CGROUP_ROOT, Result, denied};

const MAX_READBACK_BYTES: u64 = 512;

/// The isolation state the Warden observed for this exact target since `since`.
/// `None` is unknown.
pub(super) fn network_state(
    target: &CgroupTarget,
    warden_uid: u32,
    since: Timestamp,
) -> Result<Option<bool>> {
    let boot = current_boot_id().ok_or_else(denied)?;
    let scope = format!("{CGROUP_ROOT}/{}", target.path);
    let digest = NetworkReadback::target(&boot, &scope, target.kernel_id.get());
    let Some(report) = read(digest, warden_uid)? else {
        return Ok(None);
    };
    Ok(state(
        &report,
        digest,
        since.as_second(),
        Timestamp::now().as_second(),
    ))
}

fn state(report: &NetworkReadback, target: ContentDigest, since: i64, now: i64) -> Option<bool> {
    (report.target_digest == target
        && (since..=now).contains(&report.observed_unix)
        && report.ingress == report.egress)
        .then_some(report.ingress)
}

fn read(target: ContentDigest, warden_uid: u32) -> io::Result<Option<NetworkReadback>> {
    let root = File::from(open_dir_nofollow(Path::new("/"))?);
    let run = open_dir_at(root.as_fd(), Path::new("run"))?;
    let service = open_dir_at(run.as_fd(), Path::new("harw-warden"))?;
    let holds = open_dir_at(service.as_fd(), Path::new("holds"))?;
    for (directory, owner) in [(&run, 0), (&service, 0), (&holds, warden_uid)] {
        let metadata = directory.metadata()?;
        if metadata.uid() != owner || metadata.mode() & 0o022 != 0 {
            return Err(denied());
        }
    }
    let directory = open_dir_at(holds.as_fd(), Path::new("readback"))?;
    let parent = directory.metadata()?;
    if parent.uid() != warden_uid || parent.mode() & 0o7777 != 0o2750 {
        return Err(denied());
    }
    let slot = NetworkReadback::slot(target);
    let name = Path::new(&slot);
    let file = match open_beneath(directory.as_fd(), name, OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let before = file.metadata()?;
    if !before.is_file()
        || before.len() > MAX_READBACK_BYTES
        || before.uid() != warden_uid
        || before.gid() != parent.gid()
        || before.mode() & 0o7777 != 0o640
        || before.nlink() != 1
    {
        return Err(denied());
    }
    let mut bytes = Vec::new();
    (&file)
        .take(MAX_READBACK_BYTES + 1)
        .read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    if bytes.len() as u64 != before.len()
        || before.len() != after.len()
        || (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
        || !same_file_at(directory.as_fd(), name, &file)?
        || !same_file_at(holds.as_fd(), Path::new("readback"), &directory)?
    {
        return Err(denied());
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_fresh_uniform_report_of_the_exact_target_is_known() {
        let target = NetworkReadback::target("boot", "/sys/fs/cgroup/harw.slice/job", 7);
        let report = NetworkReadback {
            target_digest: target,
            generation: 3,
            observed_unix: 50,
            ingress: true,
            egress: true,
        };
        assert_eq!(state(&report, target, 50, 50), Some(true));
        let open = NetworkReadback {
            ingress: false,
            egress: false,
            ..report
        };
        assert_eq!(state(&open, target, 40, 60), Some(false));

        let other = NetworkReadback::target("boot", "/sys/fs/cgroup/harw.slice/job", 8);
        assert_eq!(state(&report, other, 40, 60), None);
        assert_eq!(state(&report, target, 51, 60), None);
        assert_eq!(state(&report, target, 40, 49), None);
        for (ingress, egress) in [(true, false), (false, true)] {
            let mixed = NetworkReadback {
                ingress,
                egress,
                ..report
            };
            assert_eq!(state(&mixed, target, 40, 60), None);
        }
    }
}
