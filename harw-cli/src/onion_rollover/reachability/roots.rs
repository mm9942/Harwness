//! Dedicated persistent guard state and cache, separate for each authority.
//! Arti receives validated absolute directory names and keeps its own
//! permission checks. Hold the opened identities until after the reply.
use std::os::{fd::AsFd, unix::fs::MetadataExt};
use std::path::Path;

use harw_fsutil::{ensure_owned_directory, mkdir_at, open_dir_at};
use harw_onion::{OnionClientConfig, OnionPlane};

use super::{PrivateDirectory, Result};

const STORAGE: &str = "candidate self-dial storage unavailable";

pub(super) struct ProbeRoots {
    root: PrivateDirectory,
    state: PrivateDirectory,
    cache: PrivateDirectory,
}

fn private_child(parent: &PrivateDirectory, name: &str) -> Result<PrivateDirectory> {
    parent.still_owned()?;
    let component = Path::new(name);
    if mkdir_at(parent.dir.as_fd(), component, 0o700).map_err(|_| STORAGE)? {
        parent.dir.sync_all().map_err(|_| STORAGE)?;
    }
    let dir = open_dir_at(parent.dir.as_fd(), component).map_err(|_| STORAGE)?;
    ensure_owned_directory(&dir).map_err(|_| STORAGE)?;
    let meta = dir.metadata().map_err(|_| STORAGE)?;
    if meta.mode() & 0o777 != 0o700 || !parent.same_file(name, &dir)? {
        return Err(STORAGE);
    }
    let child = PrivateDirectory {
        path: parent.path.join(name),
        dir,
    };
    child.still_owned()?;
    Ok(child)
}

impl ProbeRoots {
    pub(super) fn prepare(directory: &PrivateDirectory, plane: OnionPlane) -> Result<Self> {
        let role = match plane {
            OnionPlane::Client => "reachability-client-v1",
            OnionPlane::Internal => "reachability-internal-v1",
        };
        let root = private_child(directory, role)?;
        // A second controller must not open the same Arti work tree.
        root.dir.try_lock().map_err(|_| STORAGE)?;
        let state = private_child(&root, "state")?;
        let cache = private_child(&root, "cache")?;
        let result = Self { root, state, cache };
        result.current(directory)?;
        Ok(result)
    }

    pub(super) fn current(&self, directory: &PrivateDirectory) -> Result<()> {
        let mut identities = std::collections::BTreeSet::new();
        for entry in [directory, &self.root, &self.state, &self.cache] {
            entry.still_owned()?;
            let metadata = entry.dir.metadata().map_err(|_| STORAGE)?;
            if !identities.insert((metadata.dev(), metadata.ino())) {
                return Err(STORAGE);
            }
        }
        Ok(())
    }

    pub(super) fn config(&self, directory: &PrivateDirectory) -> Result<OnionClientConfig> {
        self.current(directory)?;
        Ok(OnionClientConfig::new(&self.state.path, &self.cache.path))
    }
}
