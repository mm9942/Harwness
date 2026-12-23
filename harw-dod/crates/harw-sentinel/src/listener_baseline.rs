//! A separate observation of the full local inventory. No rule consumes
//! this comparison as an exception, a suppression or a control decision.

use std::fs::{File, Metadata, symlink_metadata};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use std::sync::Arc;

use harw_dod_config::{LISTENER_APPROVAL_PATH, open_listener_approval};
use harw_dod_listener::ListenerSensor;
use harw_dod_signals::{EventKind, SecurityEvent};
use harw_types::{ContentDigest, dod_health::ListenerBaseline};
use jiff::Timestamp;

const HEADER: &str = "harw-listeners-v1\n";
const LENGTH: usize = HEADER.len() + 2 * 65;

#[derive(Debug)]
pub(crate) struct Approval {
    requested: bool,
    bound: Option<Bound>,
}

#[derive(Debug)]
struct Bound {
    file: File,
    original: Metadata,
    revision: ContentDigest,
    config: ContentDigest,
}

fn parse(bytes: &[u8], revision: ContentDigest, config: ContentDigest) -> Option<ContentDigest> {
    if bytes.len() != LENGTH || ContentDigest::of(bytes) != revision {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let (active, expected) = text
        .strip_prefix(HEADER)?
        .strip_suffix('\n')?
        .split_once('\n')?;
    let digest: ContentDigest = expected.parse().ok()?;
    (active == config.to_string() && expected == digest.to_string()).then_some(digest)
}

fn same_file(original: &Metadata, current: &Metadata) -> bool {
    current.is_file()
        && current.nlink() == 1
        && current.len() == LENGTH as u64
        && original.dev() == current.dev()
        && original.ino() == current.ino()
        && original.ctime() == current.ctime()
        && original.ctime_nsec() == current.ctime_nsec()
}

impl Bound {
    fn current(&self) -> Option<ContentDigest> {
        // The root-owned path was opened before Landlock. Recheck the
        // pathname and the pinned descriptor around every bounded read.
        let path = Path::new(LISTENER_APPROVAL_PATH);
        for parent in path.ancestors().skip(1) {
            let dir = symlink_metadata(parent).ok()?;
            if !dir.is_dir() || dir.uid() != 0 || dir.mode() & 0o022 != 0 {
                return None;
            }
        }
        let mut bytes = [0; LENGTH];
        self.file.read_exact_at(&mut bytes, 0).ok()?;
        let named = symlink_metadata(path).ok()?;
        if named.uid() != 0
            || named.mode() & 0o022 != 0
            || !same_file(&self.original, &named)
            || !same_file(&self.original, &self.file.metadata().ok()?)
        {
            return None;
        }
        parse(&bytes, self.revision, self.config)
    }
}

impl Approval {
    pub(crate) fn open(cli: &crate::cli::Cli, settings: &crate::DodSettings) -> Self {
        let requested = cli.listener_baseline_revision.is_some();
        let bound = cli.listener_baseline_revision.and_then(|revision| {
            if cli.proc_root != Path::new("/proc") || !cfg!(target_os = "linux") {
                return None;
            }
            let config = settings
                .profile
                .as_ref()?
                .config_digest()
                .to_string()
                .parse()
                .ok()?;
            let file = open_listener_approval().ok()?;
            let original = file.metadata().ok()?;
            let bound = Bound {
                file,
                original,
                revision,
                config,
            };
            bound.current()?;
            Some(bound)
        });
        Self { requested, bound }
    }

    fn compare(&mut self, observed: ContentDigest) -> ListenerBaseline {
        let comparison = self
            .bound
            .as_ref()
            .and_then(|bound| Some((bound.revision, bound.current()? == observed)));
        if comparison.is_none() {
            self.bound = None;
        }
        ListenerBaseline {
            observed,
            approval_requested: self.requested,
            revision: comparison.map(|(revision, _)| revision),
            matches: comparison.map(|(_, matches)| matches),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Observer {
    pub(crate) sensor: Arc<ListenerSensor>,
    pub(crate) approval: Approval,
}

impl Observer {
    pub(crate) fn observe(
        &mut self,
        events: &[SecurityEvent],
        now: Timestamp,
    ) -> Option<ListenerBaseline> {
        let mut count = 0;
        for event in events {
            if matches!(event.kind, EventKind::ListenerOpened { .. }) {
                if event.sensor.as_str() != "listener-0" || event.observed_at != now {
                    return None;
                }
                count += 1;
            }
        }
        Some(
            self.approval
                .compare(self.sensor.take_inventory(now, count)?),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_dod_signals::Sensor;

    #[test]
    fn operator_revision_binds_exact_bytes_config_and_file() -> TestResult {
        let config = ContentDigest::of(b"profile");
        let inventory = ContentDigest::of(b"inventory");
        let bytes = format!("{HEADER}{config}\n{inventory}\n").into_bytes();
        let pin = ContentDigest::of(&bytes);
        assert_eq!(parse(&bytes, pin, config), Some(inventory));
        assert_eq!(parse(&bytes, pin, inventory), None);
        let swapped = format!("{HEADER}{config}\n{config}\n").into_bytes();
        assert_eq!(parse(&swapped, pin, config), None);
        assert_eq!(
            parse(b"invalid", ContentDigest::of(b"invalid"), config),
            None
        );
        let dir = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = dir.path().join("approval");
        let other = dir.path().join("replacement");
        std::fs::write(&path, &bytes).map_err(ctx("approval"))?;
        let original = symlink_metadata(&path).map_err(ctx("metadata"))?;
        assert!(same_file(&original, &original));
        std::fs::write(&other, &bytes).map_err(ctx("duplicate"))?;
        std::fs::rename(other, &path).map_err(ctx("atomic replacement"))?;
        assert!(!same_file(
            &original,
            &symlink_metadata(&path).map_err(ctx("replacement"))?
        ));
        Ok(())
    }

    #[test]
    fn real_sensor_requires_a_complete_current_local_inventory() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("proc fixture"))?;
        let net = dir.path().join("net");
        std::fs::create_dir(&net).map_err(ctx("tables"))?;
        let header = "sl local_address rem_address st tx tr retr uid timeout inode\n";
        for name in ["tcp", "tcp6", "udp", "udp6"] {
            std::fs::write(net.join(name), header).map_err(ctx("header"))?;
        }
        let sensor = Arc::new(ListenerSensor::new(
            harw_types::SensorId::from_str("listener-0"),
            dir.path().to_owned(),
        ));
        let mut observer = Observer {
            sensor: sensor.clone(),
            approval: Approval {
                requested: true,
                bound: None,
            },
        };
        let now = Timestamp::UNIX_EPOCH;
        let poll = || sensor.poll(now).map_err(ctx("synthetic poll"));
        assert!(observer.observe(&poll()?.events, now).is_none());
        let row = "0: 0100007F:01BB 00000000:0000 0A 0 0 0 1000 0 42\n";
        std::fs::write(net.join("tcp"), format!("{header}{row}")).map_err(ctx("listener"))?;
        let events = poll()?.events;
        let observed = observer
            .observe(&events, now)
            .ok_or(TestError::Missing("inventory"))?;
        assert!(
            observed.approval_requested
                && observed.revision.is_none()
                && observed.matches.is_none()
        );
        assert!(observer.observe(&events, now).is_none());
        let mut duplicate = poll()?.events;
        duplicate.extend(events);
        assert!(observer.observe(&duplicate, now).is_none());
        let changed = row.replace("0100007F", "00000000");
        std::fs::write(net.join("tcp"), format!("{header}{changed}"))
            .map_err(ctx("bind changed"))?;
        let second = observer
            .observe(&poll()?.events, now)
            .ok_or(TestError::Missing("second inventory"))?;
        assert_ne!(observed.observed, second.observed);
        std::fs::remove_file(net.join("udp6")).map_err(ctx("table lost"))?;
        assert!(observer.observe(&poll()?.events, now).is_none());
        Ok(())
    }
}
