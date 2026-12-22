//! One bounded read from the probe's nonblocking inotify queue.
//!
//! A close of a writable handle is the only file signal represented here.
//! It gives us a directory entry name, without proof of a content change,
//! the writer's identity or a stable handle to the child.

use std::{ffi::CStr, io, mem::MaybeUninit, os::fd::OwnedFd, path::Path};

use harw_dod_signals::{EventKind, SecurityEvent};
use harw_types::SensorId;
use rustix::{
    fs::{
        OFlags, fcntl_getfl,
        inotify::{ReadFlags, Reader},
    },
    io::Errno,
};

use super::roots::Roots;

const MAX_EVENTS: usize = 128;
// Linux struct inotify_event has a 16-byte header before any name.
const READ_BYTES: usize = MAX_EVENTS * 16;

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "incomplete filesystem observation",
    )
}

fn child_path(
    root: &Path,
    flags: ReadFlags,
    cookie: u32,
    name: Option<&CStr>,
) -> io::Result<String> {
    // Exact equality rejects lost watches, queue overflow, directory events
    // and future unknown flags. CLOSE_WRITE carries no rename cookie.
    if flags != ReadFlags::CLOSE_WRITE || cookie != 0 {
        return Err(invalid());
    }
    let name = name.ok_or_else(invalid)?.to_str().map_err(|_| invalid())?;
    if matches!(name, "" | "." | "..") || name.contains('/') || name.chars().any(char::is_control) {
        return Err(invalid());
    }
    // Keep the observed spelling, even if the child has since been replaced.
    // No resolution, stat or open of a child takes place.
    root.join(name)
        .into_os_string()
        .into_string()
        .map_err(|_| invalid())
}

fn read_batch(fd: &OwnedFd, roots: &Roots, sensor: &SensorId) -> io::Result<Vec<SecurityEvent>> {
    let mut storage = [MaybeUninit::uninit(); READ_BYTES];
    let mut reader = Reader::new(fd, &mut storage);
    let mut batch = Vec::new();
    loop {
        let event = match reader.next() {
            Ok(event) => event,
            Err(Errno::AGAIN) => break,
            Err(error) => return Err(error.into()),
        };
        let path = child_path(
            roots.lookup(event.wd())?,
            event.events(),
            event.cookie(),
            event.file_name(),
        )?;
        batch.push(SecurityEvent {
            sensor: sensor.clone(),
            observed_at: jiff::Timestamp::now(),
            actor: None,
            kind: EventKind::FileWrite { path },
        });
        // Consume every prefetched record before dropping this Reader.
        // The next poll starts a new kernel read, even under continuous load.
        if reader.is_buffer_empty() {
            break;
        }
    }
    Ok(batch)
}

/// Use the same private inotify descriptor that installed these watches.
/// Return an empty batch on an idle queue. Any error invalidates the entire
/// batch and requires the caller to report degradation and retire this source.
pub(super) fn poll(
    fd: &OwnedFd,
    roots: &Roots,
    sensor: &SensorId,
) -> io::Result<Vec<SecurityEvent>> {
    if !roots.current() || !fcntl_getfl(fd)?.contains(OFlags::NONBLOCK) {
        return Err(invalid());
    }
    let batch = read_batch(fd, roots, sensor);
    if !roots.current() {
        return Err(invalid());
    }
    batch
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::inotify::{self, CreateFlags};
    use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt};

    fn fixture() -> io::Result<(tempfile::TempDir, OwnedFd, Roots, SensorId)> {
        let dir = tempfile::tempdir()?;
        let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)?;
        let roots = Roots::attach(&fd, &[dir.path().to_owned()])?;
        Ok((dir, fd, roots, SensorId::from_str("fsmon-test")))
    }

    #[test]
    fn only_a_direct_writable_close_emits_unattributed_metadata() -> io::Result<()> {
        let (dir, fd, roots, sensor) = fixture()?;
        assert!(poll(&fd, &roots, &sensor)?.is_empty());
        let nested = dir.path().join("nested");
        fs::create_dir(&nested)?;
        fs::write(nested.join("outside"), [])?;
        let target = dir.path().join(".target");
        fs::write(&target, [])?;
        let batch = poll(&fd, &roots, &sensor)?;
        assert!(matches!(batch.as_slice(), [SecurityEvent {
            sensor: actual, actor: None, kind: EventKind::FileWrite { path }, ..
        }] if actual == &sensor && Path::new(path) == target.as_path()));
        assert!(poll(&fd, &roots, &sensor)?.is_empty());
        Ok(())
    }

    #[test]
    fn multiple_batches_never_drop_prefetched_names() -> io::Result<()> {
        let (dir, fd, roots, sensor) = fixture()?;
        let paths: Vec<_> = (0..=MAX_EVENTS)
            .map(|i| dir.path().join(i.to_string()))
            .collect();
        for path in &paths {
            fs::write(path, [])?;
        }
        let mut expected = paths.iter();
        for _ in 0..paths.len() {
            let batch = poll(&fd, &roots, &sensor)?;
            assert!(batch.len() <= MAX_EVENTS);
            if batch.is_empty() {
                break;
            }
            for event in batch {
                assert!(matches!(event.kind, EventKind::FileWrite { path }
                    if expected.next().is_some_and(|next| next.as_path() == Path::new(&path))));
            }
        }
        assert!(expected.next().is_none());
        assert!(poll(&fd, &roots, &sensor)?.is_empty());
        Ok(())
    }

    #[test]
    fn an_unrepresentable_child_invalidates_the_whole_batch() -> io::Result<()> {
        let (dir, fd, roots, sensor) = fixture()?;
        fs::write(dir.path().join("first"), [])?;
        fs::write(dir.path().join(OsStr::from_bytes(b"bad-\xff")), [])?;
        assert!(poll(&fd, &roots, &sensor).is_err());
        Ok(())
    }

    #[test]
    fn replacing_an_ancestor_invalidates_pending_names() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let parent = dir.path().join("parent");
        let root = parent.join("watched");
        fs::create_dir_all(&root)?;
        let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)?;
        let roots = Roots::attach(&fd, std::slice::from_ref(&root))?;
        fs::write(root.join("pending"), [])?;
        fs::rename(&parent, dir.path().join("old"))?;
        fs::create_dir_all(&root)?;
        assert!(poll(&fd, &roots, &SensorId::from_str("fsmon-test")).is_err());
        Ok(())
    }

    #[test]
    fn anomalous_records_never_become_writes() {
        let root = Path::new("/fixture");
        for flags in [
            ReadFlags::QUEUE_OVERFLOW,
            ReadFlags::IGNORED,
            ReadFlags::UNMOUNT,
            ReadFlags::MOVE_SELF,
            ReadFlags::DELETE_SELF,
            ReadFlags::MOVED_TO,
            ReadFlags::CLOSE_WRITE | ReadFlags::ISDIR,
        ] {
            assert!(child_path(root, flags, 0, Some(c"name")).is_err());
        }
        let write = ReadFlags::CLOSE_WRITE;
        assert!(child_path(root, write, 1, Some(c"name")).is_err());
        assert!(child_path(root, write, 0, None).is_err());
        for name in [c"", c".", c"..", c"../b", c"/a", c"a/b", c"a/", c"a\nb"] {
            assert!(child_path(root, write, 0, Some(name)).is_err());
        }
    }
}
