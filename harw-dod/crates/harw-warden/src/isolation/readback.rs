//! Optional publication under the existing marker-directory Landlock rules.
//! No request can choose a path, supply file contents or request a readback.
//! Only a completed native postcondition can produce one. The independent
//! action ledger and the operator's result never depend on cache I/O.

use std::{
    fs::File,
    io::{self, Write as _},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
    time::Instant,
};

use harw_dod_warden_proto::CgroupTarget;
use harw_types::{ContentDigest, dod_audit::NetworkReadback};
use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags, openat, renameat_with, unlinkat};

use crate::log_gate::{LogGate, LogStep};

// One gate per condition. Both outlive the single action, and no line names
// a path, slot or digest.
static CACHE_LOG: Mutex<LogGate> = Mutex::new(LogGate::new());
static PUBLICATION_LOG: Mutex<LogGate> = Mutex::new(LogGate::new());

fn lock_log(gate: &Mutex<LogGate>) -> MutexGuard<'_, LogGate> {
    gate.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) struct Publisher {
    boot: String,
    cgroup_root: PathBuf,
    directory: File,
}

pub(super) struct Publication<'a> {
    directory: &'a File,
    digest: ContentDigest,
    slot: String,
}

impl Publisher {
    pub(super) fn open(holds: &Path, cgroup_root: &Path) -> Option<Self> {
        let boot = harw_dod_warden::containment::current_boot_id()?;
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let parent = File::from(openat(rustix::fs::CWD, holds, flags, Mode::empty()).ok()?);
        let uid = rustix::process::geteuid().as_raw();
        let meta = parent.metadata().ok()?;
        if uid == 0 || meta.uid() != uid || meta.mode() & 0o022 != 0 {
            return None;
        }
        let directory = File::from(openat(&parent, "readback", flags, Mode::empty()).ok()?);
        let meta = directory.metadata().ok()?;
        if meta.uid() != uid || meta.mode() & 0o7777 != 0o2750 {
            return None;
        }
        Some(Self {
            boot,
            cgroup_root: cgroup_root.to_owned(),
            directory,
        })
    }

    /// The Warden holds the action lock from admission through completion.
    /// Invalidate before any possible effect, including a lost kernel ACK.
    pub(super) fn begin(&self, target: &CgroupTarget) -> Option<Publication<'_>> {
        let scope = self.cgroup_root.join(target.path.as_str());
        let digest = NetworkReadback::target(&self.boot, scope.to_str()?, target.kernel_id.get());
        let slot = NetworkReadback::slot(digest);
        match unlinkat(&self.directory, slot.as_str(), AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {
                let recovered = lock_log(&CACHE_LOG).recovered();
                if let Some(unlogged) = recovered {
                    tracing::info!(unlogged, "native network readback cache available again");
                }
            }
            Err(_) => {
                let step = lock_log(&CACHE_LOG).hit(Instant::now());
                if step == LogStep::Quiet {
                    tracing::debug!("native network readback cache still unavailable");
                } else {
                    tracing::warn!(
                        occurrences = step.occurrences(),
                        "native network readback cache unavailable"
                    );
                }
                return None;
            }
        }
        Some(Publication {
            directory: &self.directory,
            digest,
            slot,
        })
    }
}

impl Publication<'_> {
    pub(super) fn publish(self, generation: u32, installed: bool) {
        let observation = NetworkReadback {
            target_digest: self.digest,
            generation,
            observed_unix: jiff::Timestamp::now().as_second(),
            // Native postconditions always require both exact rules or
            // both chains absent. Never infer one direction from the other.
            ingress: installed,
            egress: installed,
        };
        if self.write(&observation).is_ok() {
            let recovered = lock_log(&PUBLICATION_LOG).recovered();
            if let Some(unlogged) = recovered {
                tracing::info!(
                    unlogged,
                    "native network readback publication available again"
                );
            }
            return;
        }
        let step = lock_log(&PUBLICATION_LOG).hit(Instant::now());
        if step == LogStep::Quiet {
            tracing::debug!("native network readback publication still unavailable");
        } else {
            tracing::warn!(
                occurrences = step.occurrences(),
                "native network readback publication unavailable"
            );
        }
    }

    fn write(&self, observation: &NetworkReadback) -> io::Result<()> {
        const NEXT: &str = ".next";
        match unlinkat(self.directory, NEXT, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
        let mut file = File::from(openat(
            self.directory,
            NEXT,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR | Mode::RGRP,
        )?);
        file.write_all(&serde_json::to_vec(observation)?)?;
        file.sync_all()?;
        renameat_with(
            self.directory,
            NEXT,
            self.directory,
            self.slot.as_str(),
            RenameFlags::empty(),
        )?;
        self.directory.sync_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_redacted_readback_is_published_without_touching_a_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let directory = File::open(dir.path())?;
        let digest = NetworkReadback::target("boot", "/secret/cgroup", 123);
        let slot = NetworkReadback::slot(digest);
        std::fs::write(dir.path().join("123"), [])?;
        let proof = Publication {
            directory: &directory,
            digest,
            slot: slot.clone(),
        };
        proof.publish(1234, true);
        let bytes = std::fs::read(dir.path().join(slot))?;
        let parsed: NetworkReadback = serde_json::from_slice(&bytes)?;
        assert_eq!(parsed.generation, 1234);
        assert!(parsed.ingress && parsed.egress);
        assert_eq!(parsed.target_digest, digest);
        assert!(!String::from_utf8_lossy(&bytes).contains("secret"));
        assert!(dir.path().join("123").is_file());
        assert!(!dir.path().join(".next").exists());
        Ok(())
    }
}
