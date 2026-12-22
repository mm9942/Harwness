//! Restricted live readback for verified Sentinel records. No client path,
//! command, policy update, target movement, or privileged socket is accepted.

use std::{
    fs::File,
    io::Read as _,
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_dod_client::{FindingLine, is_uuid_v4};
use harw_fsutil::{OpenMode, open_beneath, open_dir_at, open_dir_nofollow, same_file_at};
use harw_ops::dod_assignment::{DodIncidentRef, containment::ObservedTarget};
use harw_protocol::dod::{
    LiveContainment, MAX_CONTAINMENT_AGE_SECS, containment_plan::TargetImpact,
};
use harw_types::{CgroupId, ContentDigest, dod_audit::NetworkReadback};
use time::OffsetDateTime;

use super::DodSystemSource;

const MOUNT: &str = "/sys/fs/cgroup";
const CGROUP2_MAGIC: i128 = 0x6367_7270;

pub(super) struct Collector {
    root: File,
    boot: String,
    network: Option<NetworkReader>,
}

impl Collector {
    pub(super) fn open() -> Option<Self> {
        let mut reader = Self::cgroups()?;
        reader.network = NetworkReader::open();
        Some(reader)
    }

    /// Workload correlation needs only the local mount and this boot.
    pub(super) fn cgroups() -> Option<Self> {
        let root = File::from(open_dir_nofollow(Path::new(MOUNT)).ok()?);
        if i128::from(rustix::fs::fstatfs(&root).ok()?.f_type) != CGROUP2_MAGIC {
            return None;
        }
        let mut boot = String::new();
        File::open("/proc/sys/kernel/random/boot_id")
            .ok()?
            .take(64)
            .read_to_string(&mut boot)
            .ok()?;
        let boot = boot.trim_end_matches('\n');
        is_uuid_v4(boot).then(|| Self {
            root,
            boot: boot.to_owned(),
            network: None,
        })
    }

    #[cfg(test)]
    pub(super) fn fixture(root: File, boot: String) -> Self {
        Self {
            root,
            boot,
            network: None,
        }
    }

    /// Anchor the kernel identity while a caller checks independent evidence.
    pub(super) fn pin(&self, row: &FindingLine, now: OffsetDateTime) -> Option<File> {
        let scope = row.scope.as_deref()?;
        let kid = row.cgroup_kid?;
        if row.scope_boot.as_deref()? != self.boot
            || row.schema_version != Some(4)
            || row.dispatch.is_none()
            || row.record_digest.is_none()
            || row.scope_obfuscated
            || row.first_seen? > row.observed_at
            || row.observed_at > now
            || kid == 0
        {
            return None;
        }
        let relative = scope.strip_prefix("/sys/fs/cgroup/")?;
        if relative
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
        {
            return None;
        }
        let relative = Path::new(relative);
        let target = open_beneath(self.root.as_fd(), relative, OpenMode::read_only()).ok()?;
        let before = target.metadata().ok()?;
        let device = self.root.metadata().ok()?.dev();
        if !before.is_dir() || before.ino() != kid || before.dev() != device {
            return None;
        }
        Some(target)
    }

    pub(super) fn sample(&self, row: &FindingLine, now: OffsetDateTime) -> Option<LiveContainment> {
        let target = self.pin(row, now)?;
        let scope = row.scope.as_deref()?;
        let kid = row.cgroup_kid?;
        // Never derive one dimension from another. An inaccessible control
        // does not invalidate a verified observation of cgroup.events.
        let freeze_requested =
            read(&target, "cgroup.freeze", 8).and_then(|value| bit(value.trim_end_matches('\n')));
        let kernel_frozen = read(&target, "cgroup.events", 4096).and_then(|value| frozen(&value));
        let target_digest = NetworkReadback::target(&self.boot, scope, kid);
        let warden_marker_present = self.network.as_ref().and_then(|cache| cache.marker(kid));
        let hold = if warden_marker_present == Some(true) && freeze_requested == Some(true) {
            row.record_digest.as_deref().and_then(|hex| {
                super::defense_audit::timed_hold(
                    hex.parse().ok()?,
                    kid,
                    row.observed_at.unix_timestamp(),
                    now.unix_timestamp(),
                )
            })
        } else {
            None
        };
        let network = self
            .network
            .as_ref()
            .and_then(|cache| cache.read(target_digest))
            .filter(|snapshot| {
                valid_readback(
                    snapshot,
                    target_digest,
                    row.observed_at.unix_timestamp(),
                    now.unix_timestamp(),
                )
            });
        // Reopening from the anchored mount catches a removed or replaced
        // ancestor as well as a target whose name was immediately recycled.
        self.pin(row, now)?;
        Some(LiveContainment {
            target_digest: target_digest.to_string(),
            observed_unix: now.unix_timestamp(),
            freeze_requested,
            kernel_frozen,
            warden_marker_present,
            warden_hold_checked_unix: hold.map(|sample| sample.checked_unix),
            warden_thaw_at_unix: hold.map(|sample| sample.thaw_at_unix),
            network_generation: network.map(|sample| sample.generation),
            network_observed_unix: network.map(|sample| sample.observed_unix),
            network_ingress: network.map(|sample| sample.ingress),
            network_egress: network.map(|sample| sample.egress),
        })
    }

    /// The pinned cgroup of a row with its size. A failed count stays unknown.
    fn target(&self, row: &FindingLine, now: OffsetDateTime) -> Option<ObservedTarget> {
        let target = self.pin(row, now)?;
        let path = row.scope.as_deref()?.strip_prefix("/sys/fs/cgroup/")?;
        let observed = ObservedTarget {
            path: CgroupId::try_from_str(path).ok()?,
            kernel_id: NonZeroU64::new(row.cgroup_kid?)?,
            boot_id: self.boot.clone(),
            first_seen: row.first_seen?,
            digest: row.scope_identity()?,
            impact: TargetImpact {
                tasks: read(&target, "pids.current", 32)
                    .and_then(|value| count(value.trim_end_matches('\n'))),
                child_groups: read(&target, "cgroup.stat", 4096)
                    .and_then(|value| descendants(&value)),
            },
        };
        self.pin(row, now)?;
        Some(observed)
    }
}

impl DodSystemSource {
    /// The cgroup of exactly this finding, pinned while it was read. Reads
    /// only. None means unknown, also for a cgroup which no longer exists.
    #[must_use]
    pub fn observed_target(
        &self,
        incident: &DodIncidentRef,
        now: OffsetDateTime,
    ) -> Option<ObservedTarget> {
        let capture = self.tail(now).ok()??;
        if capture.unstable {
            return None;
        }
        let digest = incident.record_digest.to_string();
        let mut lines = capture.tail.lines.iter().filter(|line| {
            line.finding_id == incident.finding
                && line.instance.as_deref() == Some(incident.cursor.instance.as_str())
                && line.seq == Some(incident.cursor.seq)
                && line.record_digest.as_deref() == Some(digest.as_str())
        });
        let line = lines.next()?;
        if lines.next().is_some() {
            return None;
        }
        Collector::cgroups()?.target(line, now)
    }
}

fn read(directory: &File, name: &str, limit: u64) -> Option<String> {
    let file = open_beneath(directory.as_fd(), Path::new(name), OpenMode::read_only()).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut value = String::new();
    file.take(limit + 1).read_to_string(&mut value).ok()?;
    (value.len() as u64 <= limit).then_some(value)
}

fn bit(raw: &str) -> Option<bool> {
    match raw {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

fn frozen(events: &str) -> Option<bool> {
    let mut values = events
        .lines()
        .filter_map(|line| line.strip_prefix("frozen "));
    let state = bit(values.next()?)?;
    values.next().is_none().then_some(state)
}

fn count(raw: &str) -> Option<u64> {
    raw.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| raw.parse().ok())
        .flatten()
}

fn descendants(stat: &str) -> Option<u64> {
    let mut values = stat
        .lines()
        .filter_map(|line| line.strip_prefix("nr_descendants "));
    let state = count(values.next()?)?;
    values.next().is_none().then_some(state)
}

struct NetworkReader {
    directory: Option<File>,
    holds: File,
    uid: u32,
}

impl NetworkReader {
    fn open() -> Option<Self> {
        let root = File::from(open_dir_nofollow(Path::new("/")).ok()?);
        let uid = super::defense_audit::installed_uid(&root, "harw-warden").ok()?;
        let run = open_dir_at(root.as_fd(), Path::new("run")).ok()?;
        let service = open_dir_at(run.as_fd(), Path::new("harw-warden")).ok()?;
        let holds = open_dir_at(service.as_fd(), Path::new("holds")).ok()?;
        for (dir, owner) in [(&run, 0), (&service, 0), (&holds, uid)] {
            let metadata = dir.metadata().ok()?;
            if metadata.uid() != owner || metadata.mode() & 0o022 != 0 {
                return None;
            }
        }
        let directory = open_dir_at(holds.as_fd(), Path::new("readback"))
            .ok()
            .filter(|dir| {
                dir.metadata()
                    .is_ok_and(|m| m.uid() == uid && m.mode() & 0o7777 == 0o2750)
            });
        Some(Self {
            directory,
            holds,
            uid,
        })
    }

    fn marker(&self, kid: u64) -> Option<bool> {
        use rustix::fs::{AtFlags, FileType, statat};
        match statat(
            &self.holds,
            kid.to_string().as_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Err(rustix::io::Errno::NOENT) => Some(false),
            Ok(stat)
                if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                    && stat.st_uid == self.uid
                    && stat.st_mode & 0o022 == 0
                    && stat.st_nlink == 1
                    && stat.st_size == 0 =>
            {
                Some(true)
            }
            _ => None,
        }
    }

    fn read(&self, target: ContentDigest) -> Option<NetworkReadback> {
        let directory = self.directory.as_ref()?;
        let slot = NetworkReadback::slot(target);
        let name = Path::new(&slot);
        let file = open_beneath(directory.as_fd(), name, OpenMode::read_only()).ok()?;
        let before = file.metadata().ok()?;
        if !before.is_file()
            || before.len() > 512
            || before.uid() != self.uid
            || before.gid() != directory.metadata().ok()?.gid()
            || before.mode() & 0o7777 != 0o640
            || before.nlink() != 1
        {
            return None;
        }
        let mut bytes = Vec::new();
        (&file).take(513).read_to_end(&mut bytes).ok()?;
        let after = file.metadata().ok()?;
        if bytes.len() as u64 != before.len()
            || before.len() != after.len()
            || (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
            || !same_file_at(directory.as_fd(), name, &file).ok()?
            || !same_file_at(self.holds.as_fd(), Path::new("readback"), directory).ok()?
        {
            return None;
        }
        serde_json::from_slice(&bytes).ok()
    }
}

fn valid_readback(report: &NetworkReadback, target: ContentDigest, since: i64, now: i64) -> bool {
    report.target_digest == target
        && (since.max(0)..=now).contains(&report.observed_unix)
        && now.abs_diff(report.observed_unix) <= MAX_CONTAINMENT_AGE_SECS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};
    type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    const BOOT: &str = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b";

    fn row(kid: u64) -> Result<FindingLine> {
        Ok(serde_json::from_value(serde_json::json!({
            "schema_version":4, "host":"host", "rule_id":"exec", "severity":"high", "summary":"untrusted",
            "finding_id":"a1b2c3d4-e5f6-4a7b-9c8d-0e1f2a3b4c5d", "record_digest":"ab".repeat(32),
            "observed_at":"2026-09-27T11:00:00Z", "first_seen":"2026-09-27T10:00:00Z",
            "scope":"/sys/fs/cgroup/job", "cgroup_kid":kid, "scope_boot":BOOT,
            "instance":BOOT,"seq":1,"dispatch":{"sensor":"exec","uid":1000,"loopback":false}
        }))?)
    }

    #[test]
    fn exact_target_distinguishes_pending_freeze_and_rejects_reuse() -> Result {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("job");
        fs::create_dir(&path)?;
        fs::write(path.join("cgroup.freeze"), "1\n")?;
        fs::write(path.join("cgroup.events"), "populated 1\nfrozen 0\n")?;
        let collector = Collector::fixture(File::open(dir.path())?, BOOT.into());
        let row = row(path.metadata()?.ino())?;
        let now = row.observed_at;
        let sample = collector.sample(&row, now).ok_or("missing live target")?;
        assert_eq!(sample.freeze_requested, Some(true));
        assert_eq!(sample.kernel_frozen, Some(false));
        assert_eq!(sample.network_ingress, None);
        let mut wrong_boot = row.clone();
        wrong_boot.scope_boot = None;
        assert!(collector.sample(&wrong_boot, now).is_none());
        fs::rename(&path, dir.path().join("old"))?;
        fs::create_dir(&path)?;
        assert!(collector.sample(&row, now).is_none());
        fs::remove_dir(&path)?;
        symlink(dir.path().join("old"), &path)?;
        assert!(collector.sample(&row, now).is_none());
        Ok(())
    }

    #[test]
    fn a_target_keeps_its_identity_when_a_count_is_unreadable() -> Result {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("job");
        fs::create_dir(&path)?;
        fs::write(path.join("pids.current"), "7\n")?;
        fs::write(
            path.join("cgroup.stat"),
            "nr_descendants 0\nnr_dying_descendants 3\n",
        )?;
        let collector = Collector::fixture(File::open(dir.path())?, BOOT.into());
        let kid = path.metadata()?.ino();
        let row = row(kid)?;
        let now = row.observed_at;
        let target = collector.target(&row, now).ok_or("missing target")?;
        assert_eq!(target.path.as_str(), "job");
        assert_eq!(target.kernel_id.get(), kid);
        assert_eq!(Some(target.digest), row.scope_identity());
        assert_eq!(Some(target.first_seen), row.first_seen);
        assert_eq!(target.impact.tasks, Some(7));
        assert_eq!(target.impact.child_groups, Some(0));
        fs::write(path.join("pids.current"), "+7\n")?;
        fs::write(
            path.join("cgroup.stat"),
            "nr_descendants 0\nnr_descendants 1\n",
        )?;
        let unclear = collector.target(&row, now).ok_or("missing target")?;
        assert_eq!(unclear.impact, TargetImpact::default());
        assert!(target.same(&unclear));
        fs::rename(&path, dir.path().join("old"))?;
        fs::create_dir(&path)?;
        assert!(collector.target(&row, now).is_none());
        Ok(())
    }

    #[test]
    fn malformed_kernel_samples_and_other_network_targets_are_unknown() {
        for value in [
            "frozen 2",
            "frozen 1\nfrozen 0",
            "populated 1",
            "frozen 1 extra",
        ] {
            assert_eq!(frozen(value), None);
        }
        let target = NetworkReadback::target("a", "/scope", 7);
        let row = NetworkReadback {
            target_digest: target,
            generation: 1,
            observed_unix: 20,
            ingress: true,
            egress: false,
        };
        assert!(valid_readback(&row, target, 1, 50));
        assert!(!valid_readback(&row, target, 1, 51));
        assert!(!valid_readback(&row, target, 1, 19));
        assert!(!valid_readback(&row, target, 21, 22));
        assert!(!valid_readback(
            &row,
            NetworkReadback::target("b", "/scope", 7),
            1,
            22
        ));
        assert!(!valid_readback(
            &row,
            NetworkReadback::target("a", "/scope", 8),
            1,
            22
        ));
    }
}
