//! The public executable is also the shell's entry point. Its single rename
//! commits a switch. The journal allows readers to identify either side and
//! the next locked writer to repair the compatibility marker. Replay never
//! publishes an executable, selects a third version or runs an agent.

use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::Path;

use harw_agent_artifact::ArtifactDigest;
use serde::{Deserialize, Serialize};

use super::{
    BUILD_RECORD_FILE, BinDir, BuildRecord, CURRENT_MARKER, InstalledVersion, check_name, invalid,
    make_symlink, read_file, version,
};
use crate::error::CompileError;

const JOURNAL: &str = ".switch-v1.json";
const SCHEMA: &str = "harwness.agent-switch/v1";

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Switch {
    schema: String,
    name: String,
    #[serde(deserialize_with = "Option::deserialize")]
    before: Option<Image>,
    after: Image,
}

/// The raw receipt pins even sequence/time and the original v1 bytes.
/// A v1 file has no recorded file digest, so observe it before the switch.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Image {
    dir: String,
    receipt: String,
    file: String,
    symlink: bool,
}

impl Image {
    fn capture(v: &InstalledVersion, symlink: bool) -> Result<Self, CompileError> {
        let receipt = read_file(&v.dir.join(BUILD_RECORD_FILE), false)?;
        let file = match &v.record.local {
            Some(local) => local.file_blake3.clone(),
            None => ArtifactDigest::of(&read_file(&v.file, true)?).to_hex(),
        };
        Ok(Self {
            dir: v.dir_name.clone(),
            receipt: ArtifactDigest::of(&receipt).to_hex(),
            file,
            symlink,
        })
    }

    fn verified(&self, bin: &BinDir, name: &str) -> Result<InstalledVersion, CompileError> {
        let v = bin.read_version(name, &self.dir)?;
        if !v.record.executable() || Self::capture(&v, self.symlink)? != *self {
            return Err(invalid());
        }
        Ok(v)
    }
}

fn check_transition(
    before: Option<&InstalledVersion>,
    next: &InstalledVersion,
) -> Result<(), CompileError> {
    let record = &next.record;
    if !record.selectable() {
        return Err(invalid());
    }
    if let Some(old) = before {
        let prior = &old.record;
        if prior.definition_id != record.definition_id
            || version(&record.version)?
                .0
                .cmp_precedence(&version(&prior.version)?.0)
                .is_lt()
            || version(&record.harw_version)?
                .0
                .cmp_precedence(&version(&prior.harw_version)?.0)
                .is_lt()
        {
            return Err(CompileError::Other("refusing owner change or downgrade".into()));
        }
    }
    Ok(())
}

fn missing(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

impl BinDir {
    fn pending_switch(&self, name: &str) -> Result<Option<Switch>, CompileError> {
        let path = self.versions_dir(name).join(JOURNAL);
        if missing(&path) {
            return Ok(None);
        }
        let bytes = read_file(&path, false)?;
        let intent: Switch = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if intent.schema != SCHEMA
            || intent.name != name
            || intent.before.as_ref().is_some_and(|v| v.dir == intent.after.dir)
        {
            return Err(invalid());
        }
        Ok(Some(intent))
    }

    pub(super) fn active(&self, name: &str) -> Result<Option<InstalledVersion>, CompileError> {
        check_name(name)?;
        match self.pending_switch(name)? {
            Some(intent) => self.observe(&intent),
            None => self.steady_state(name),
        }
    }

    // An old marker with the new executable is the one permitted split.
    // A missing marker is the old state only for a first installation.
    fn observe(&self, intent: &Switch) -> Result<Option<InstalledVersion>, CompileError> {
        let name = &intent.name;
        let before = intent
            .before
            .as_ref()
            .map(|i| i.verified(self, name))
            .transpose()?;
        let after = intent.after.verified(self, name)?;
        check_transition(before.as_ref(), &after)?;
        let marker = self.versions_dir(name).join(CURRENT_MARKER);
        let marked = if missing(&marker) {
            None
        } else {
            let bytes = read_file(&marker, false)?;
            let text = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
            Some(text.trim().to_owned())
        };
        let prior = before.as_ref().map(|v| &v.dir_name);
        let link = self.link(name);
        let (was_old, is_new) = if missing(&link) {
            (before.is_none(), false)
        } else if link.is_symlink() {
            let target = fs::read_link(&link).map_err(CompileError::io("read active pointer"))?;
            let destination = self.root.join(target);
            let matches = |image: &Image| {
                image.symlink && destination == self.versions_dir(name).join(&image.dir).join(name)
            };
            (intent.before.as_ref().is_some_and(matches), matches(&intent.after))
        } else {
            let file = ArtifactDigest::of(&read_file(&link, true)?).to_hex();
            let matches = |image: &Image| !image.symlink && image.file == file;
            (intent.before.as_ref().is_some_and(matches), matches(&intent.after))
        };
        let mut selected = match (was_old, is_new) {
            (true, false) if marked.as_ref() == prior => before,
            (false, true)
                if marked.as_ref() == prior || marked.as_ref() == Some(&after.dir_name) =>
            {
                Some(after)
            }
            _ => return Err(invalid()),
        };
        if let Some(v) = &mut selected {
            v.current = true;
        }
        Ok(selected)
    }

    // Caller holds the per-name lock. A second interruption can leave only
    // the same journal with the old or the already-reconciled marker.
    pub(super) fn recover_switch(&self, name: &str) -> Result<(), CompileError> {
        if let Some(intent) = self.pending_switch(name)? {
            self.finish(&intent, false)?;
        }
        Ok(())
    }

    fn finish(&self, intent: &Switch, committed: bool) -> Result<(), CompileError> {
        let name = &intent.name;
        let observed = self.observe(intent)?;
        let root = self.versions_dir(name);
        let switched = observed
            .as_ref()
            .is_some_and(|v| v.dir_name == intent.after.dir);
        if committed && !switched {
            return Err(invalid());
        }
        if switched {
            sync_dir(&self.root)?;
            let marker = root.join(CURRENT_MARKER);
            let bytes = format!("{}\n", intent.after.dir);
            if missing(&marker) || read_file(&marker, false)? != bytes.as_bytes() {
                publish(&root, CURRENT_MARKER, bytes.as_bytes())?;
            }
        }
        if self.steady_state(name)? != observed {
            return Err(invalid());
        }
        sync_dir(&root)?;
        fs::remove_file(root.join(JOURNAL)).map_err(CompileError::io("retire switch journal"))?;
        sync_dir(&root)
    }

    pub(super) fn promote(&self, next: &InstalledVersion) -> Result<(), CompileError> {
        let name = &next.record.name;
        let old = self.steady_state(name)?;
        check_transition(old.as_ref(), next)?;
        if old.as_ref().is_some_and(|v| v.dir_name == next.dir_name) {
            return Ok(());
        }
        let link = self.link(name);
        let temp = tempfile::tempdir_in(&self.root).map_err(CompileError::io("prepare switch"))?;
        let pending = temp.path().join("binary");
        let relative = next.file.strip_prefix(&self.root).map_err(|_| invalid())?;
        let symlink = make_symlink(relative, &pending);
        if !symlink {
            fs::copy(&next.file, &pending).map_err(CompileError::io("copy current binary"))?;
            sync_file(&pending)?;
        }
        self.check_link(next, &pending)?;
        let intent = Switch {
            schema: SCHEMA.into(),
            name: name.clone(),
            before: old
                .as_ref()
                .map(|v| Image::capture(v, link.is_symlink()))
                .transpose()?,
            after: Image::capture(next, symlink)?,
        };
        // A copy cannot distinguish different receipts for identical bytes.
        // Reject an ambiguous transition before publishing even the intent.
        if intent.before.as_ref().is_some_and(|prior| {
            !prior.symlink && !symlink && prior.file == intent.after.file
        }) {
            return Err(CompileError::Other(
                "identical copies cannot distinguish these installation records".into(),
            ));
        }
        let json = serde_json::to_vec(&intent).map_err(|_| invalid())?;
        sync_dir(&self.root.join(super::VERSIONS_DIR))?;
        sync_dir(&self.root)?;
        publish(&self.versions_dir(name), JOURNAL, &json)?;
        if self.pending_switch(name)?.as_ref() != Some(&intent) {
            return Err(invalid());
        }
        fs::rename(pending, link).map_err(CompileError::io("switch current binary"))?;
        self.finish(&intent, true)
    }
}

fn publish(dir: &Path, file: &str, bytes: &[u8]) -> Result<(), CompileError> {
    let mut temp = tempfile::NamedTempFile::new_in(dir)
        .map_err(CompileError::io("stage switch metadata"))?;
    temp.write_all(bytes).map_err(CompileError::io("write switch metadata"))?;
    temp.as_file().sync_all().map_err(CompileError::io("sync switch metadata"))?;
    temp.persist(dir.join(file))
        .map_err(|e| CompileError::io("publish switch metadata")(e.error))?;
    sync_dir(dir)
}

fn sync_file(path: &Path) -> Result<(), CompileError> {
    File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.sync_all())
        .map_err(CompileError::io("sync staged file"))
}

pub(super) fn sync_dir(path: &Path) -> Result<(), CompileError> {
    #[cfg(unix)]
    File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(CompileError::io("sync install directory"))?;
    // std does not offer portable directory synchronization. No guarantee
    // about power-loss ordering is made on these platforms.
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub(super) fn sync_staged(dir: &Path, record: &BuildRecord) -> Result<(), CompileError> {
    sync_file(&dir.join(BUILD_RECORD_FILE))?;
    sync_file(&dir.join(&record.file))?;
    if let Some(local) = &record.local
        && !local.package.is_empty()
    {
        let package = dir.join("package");
        for (file, _) in &local.package {
            sync_file(&package.join(file))?;
        }
        sync_dir(&package)?;
    }
    sync_dir(dir)
}
