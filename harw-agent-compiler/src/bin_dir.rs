//! `~/.harw/bin`: installed compiled agents and their versions.
//!
//! # Layout
//! ```text
//! ~/.harw/bin/
//!   <name>                                  → symlink to the current version (copy where symlinks fail)
//!   .versions/<name>/current                checked compatibility marker
//!   .versions/<name>/.switch-v1.json        pending pointer transition
//!   .versions/<name>/<id>/<name>           binary (or <name>.harwa for --artifact-only)
//!   .versions/<name>/<id>/build.json       local build record
//!   .runners/<target>/<harw-version>/harw-agent-runner  runner copy from `make install`
//! ```
//!
//! V2 ids bind the definition version, short artifact digest, backend and
//! full local identity. A prepared version becomes current only through a
//! verified local pointer switch. The public executable rename commits it.
//! Only a verified journal can explain an old marker after that rename.
//! The directory belongs to the installing user. These checks
//! detect inconsistent local state and do not authenticate a publisher.

mod switch;

use std::fs::{self, File};
use std::path::{Path, PathBuf};

use harw_agent_artifact::{Artifact, ArtifactDigest, EmbeddedArtifact, TransportProfile};
use harw_agent_dsl::ids::Version;
use harw_agent_dsl::ir_v2::TargetSpec;
use serde::{Deserialize, Serialize};

use crate::error::CompileError;

/// Name of the versions directory under the bin directory.
pub const VERSIONS_DIR: &str = ".versions";

/// Marker file with the current version's directory name.
pub const CURRENT_MARKER: &str = "current";

/// Build record file name.
pub const BUILD_RECORD_FILE: &str = "build.json";

/// Schema label of [`BuildRecord`].
pub const BUILD_RECORD_SCHEMA: &str = "harwness.agent-build/v2";
const LEGACY_SCHEMA: &str = "harwness.agent-build/v1";

/// A local file observation. An installed file does not identify a process,
/// authenticated source checkout or remote deployment. Ignore such claims
/// when reading a local receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalIdentity {
    /// BLAKE3 of the entire file, including the runner and footer if present.
    pub file_blake3: String,
    /// Generated install files in package order, each with its own BLAKE3.
    pub package: Vec<(String, String)>,
    /// No verified source revision is provided by either backend.
    #[serde(skip_deserializing)]
    pub source_revision: Option<String>,
    /// No running process was observed.
    #[serde(skip_deserializing)]
    pub runtime_proof: Option<String>,
    /// A remote installation requires its own independent evidence.
    #[serde(skip_deserializing)]
    pub remote_identity: Option<String>,
}

/// What `build.json` records about one build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildRecord {
    /// [`BUILD_RECORD_SCHEMA`] for new installations.
    pub schema: String,
    /// Binary name.
    pub name: String,
    /// Definition ID.
    pub definition_id: String,
    /// Definition version.
    pub version: String,
    /// Artifact digest (hex).
    pub artifact_digest: String,
    /// Exact linked executable, including its footer. Absent for bare artifacts
    /// and older unpinned v1 records. This pin checks local consistency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_digest: Option<String>,
    /// v7 snapshot digest of the compiled IR (hex).
    pub snapshot: String,
    /// v7 snapshot of the lowered definition before the compiler passes
    /// (compared by `harw agent list` to detect stale builds).
    #[serde(default)]
    pub source_snapshot: String,
    /// Built-in interfaces.
    pub interfaces: Vec<String>,
    /// harw version of the compiler.
    pub harw_version: String,
    /// Build time, RFC 3339.
    pub built_at: String,
    /// Build time, Unix seconds.
    pub built_at_unix: i64,
    /// Install order within this agent's versions (set by
    /// [`BinDir::install`]; the primary sort key).
    #[serde(default)]
    pub sequence: u64,
    /// `artifact`, `artifact-only` or `native`.
    pub backend: String,
    /// Target triple.
    pub target: String,
    /// File name inside the version directory.
    pub file: String,
    /// Absent on legacy v1 records.
    #[serde(default)]
    pub local: Option<LocalIdentity>,
}

fn invalid() -> CompileError {
    CompileError::Other("inconsistent agent install identity or current pointer".into())
}

fn check_name(name: &str) -> Result<(), CompileError> {
    if name.starts_with('.') || name == BUILD_RECORD_FILE
        || Path::new(name).file_name().is_none_or(|part| part != name)
    {
        return Err(invalid());
    }
    Ok(())
}

fn version(value: &str) -> Result<Version, CompileError> {
    serde_json::from_value(serde_json::Value::String(value.to_owned())).map_err(|_| invalid())
}

impl BuildRecord {
    // Keep the run command bound to the bytes it will actually execute.
    // v2 must agree with the independently recorded file observation. A
    // pinned v1 preimage can still be read, never promoted to a new selection.
    pub(crate) fn matches_binary(
        &self, target: &str, root: &str, artifact: &str, bytes: &[u8],
    ) -> bool {
        self.executable()
            && ((self.schema == BUILD_RECORD_SCHEMA
                && self.local.as_ref().is_some_and(|local|
                    Some(local.file_blake3.as_str()) == self.executable_digest.as_deref()))
                || (self.schema == LEGACY_SCHEMA && self.local.is_none()))
            && self.harw_version == crate::env::HARW_VERSION
            && self.target == target
            && self.definition_id == root
            && self.artifact_digest == artifact
            && self.executable_digest.as_deref()
                == Some(harw_agent_artifact::ArtifactDigest::of(bytes).to_hex().as_str())
    }

    fn executable(&self) -> bool {
        matches!(self.backend.as_str(), "artifact" | "native") && self.file == self.name
    }

    fn selectable(&self) -> bool {
        self.executable() && self.local.is_some() && self.target == crate::env::host_target()
    }

    // Keep identical rebuilds idempotent. Different runners, profiles, targets
    // and staged artifacts never share a mutable directory with the active file.
    fn directory(&self) -> Result<String, CompileError> {
        let base = BinDir::version_dir_name(&self.version, &self.artifact_digest);
        if self.schema == LEGACY_SCHEMA && self.local.is_none() {
            return Ok(base);
        }
        if self.schema != BUILD_RECORD_SCHEMA || self.local.is_none() {
            return Err(invalid());
        }
        let mut identity = self.clone();
        identity.built_at.clear();
        identity.built_at_unix = 0;
        identity.sequence = 0;
        let encoded = serde_json::to_vec(&identity).map_err(|_| invalid())?;
        Ok(format!("{base}-{}-{}", self.backend, ArtifactDigest::of(&encoded)))
    }

    fn verify(&self, bytes: &[u8]) -> Result<(), CompileError> {
        check_name(&self.name)?;
        version(&self.version)?;
        version(&self.harw_version)?;
        let target = TargetSpec::from_triple(&self.target).ok_or_else(invalid)?;
        let image = ArtifactDigest::of(bytes).to_hex();
        match (self.executable(), self.executable_digest.as_deref()) {
            (true, Some(pin)) if pin == image => {}
            (true, None) if self.schema == LEGACY_SCHEMA => {}
            (false, None) => {}
            _ => return Err(invalid()),
        }
        let artifact = if self.executable() {
            let embedded = EmbeddedArtifact::from_executable_bytes(bytes)?;
            if embedded.runner_len() == 0 {
                return Err(invalid());
            }
            embedded.into_artifact()
        } else if self.backend == "artifact-only" && self.file == format!("{}.harwa", self.name) {
            Artifact::from_bytes(bytes)?
        } else {
            return Err(invalid());
        };
        let ir = crate::artifact_out::ir_from_artifact(&artifact)?;
        if !ir.verify_snapshot()
            || (!ir.requirements.targets.is_empty() && !ir.requirements.targets.contains(&target))
            || self.artifact_digest != artifact.digest().to_hex()
            || self.name != ir.binary.name
            || self.definition_id != ir.id.to_string()
            || self.version != ir.version.0.to_string()
            || self.snapshot != ir.snapshot.map(|s| s.digest).unwrap_or_default()
            || !ir.binary.interfaces.iter().map(|i| i.as_str())
                .eq(self.interfaces.iter().map(String::as_str))
            || self.local.as_ref().is_some_and(|local| {
                local.file_blake3 != image
            })
        {
            return Err(invalid());
        }
        Ok(())
    }
}

/// One installed version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstalledVersion {
    /// Directory name (`<version>-<digest12>-<backend>-<identity>`).
    pub dir_name: String,
    /// The version directory.
    pub dir: PathBuf,
    /// The installed file.
    pub file: PathBuf,
    /// The record.
    pub record: BuildRecord,
    /// Whether `~/.harw/bin/<name>` points at it.
    pub current: bool,
}

/// A removed (or, dry run, removable) version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemovedVersion {
    /// Agent name.
    pub name: String,
    /// Directory name.
    pub dir_name: String,
    /// Bytes freed.
    pub bytes: u64,
}

/// The bin directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinDir {
    root: PathBuf,
}

impl BinDir {
    /// The bin directory at `root` (`~/.harw/bin`).
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// The root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `~/.harw/bin/<name>`.
    #[must_use]
    pub fn link(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// `~/.harw/bin/.versions/<name>`.
    #[must_use]
    pub fn versions_dir(&self, name: &str) -> PathBuf {
        self.root.join(VERSIONS_DIR).join(name)
    }

    /// `<version>-<first 12 hex of the digest>`.
    #[must_use]
    pub fn version_dir_name(version: &str, digest: &str) -> String {
        let short: String = digest.chars().take(12).collect();
        format!("{version}-{short}")
    }

    // Serialize install, restore and prune per agent. Readers still verify
    // both pointers and the file, even if a writer was interrupted.
    fn lock(&self, name: &str) -> Result<File, CompileError> {
        check_name(name)?;
        let root = self.versions_dir(name);
        for path in [self.root.join(VERSIONS_DIR), root.clone()] {
            fs::create_dir_all(&path).map_err(CompileError::io("create version store"))?;
            if !fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
                return Err(invalid());
            }
        }
        let path = root.join(".install.lock");
        if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
            return Err(invalid());
        }
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .map_err(CompileError::io("open install lock"))?;
        lock.lock().map_err(CompileError::io("lock version store"))?;
        self.recover_switch(name)?;
        Ok(lock)
    }

    /// Prepares a verified local version and optionally switches the binary.
    ///
    /// # Errors
    /// Rejects mismatched receipts, invalid switches and filesystem failures.
    pub fn install(
        &self,
        record: &BuildRecord,
        bytes: &[u8],
        executable: bool,
        make_current: bool,
    ) -> Result<InstalledVersion, CompileError> {
        self.install_package(record, bytes, executable, make_current, None)
            .map(|(installed, _)| installed)
    }

    pub(crate) fn install_package(
        &self,
        record: &BuildRecord,
        bytes: &[u8],
        executable: bool,
        make_current: bool,
        package: Option<TransportProfile>,
    ) -> Result<(InstalledVersion, Vec<PathBuf>), CompileError> {
        if record.schema != BUILD_RECORD_SCHEMA || executable != record.executable()
            || (!executable && (make_current || package.is_some()))
        {
            return Err(invalid());
        }
        let mut record = record.clone();
        let templates = package
            .map(crate::backend::package::package_files)
            .transpose()?
            .unwrap_or_default();
        let local = LocalIdentity {
            file_blake3: ArtifactDigest::of(bytes).to_hex(),
            package: templates
                .iter()
                .map(|file| {
                    let digest = ArtifactDigest::of(file.contents.as_bytes()).to_hex();
                    (file.name().to_owned(), digest)
                })
                .collect(),
            source_revision: None,
            runtime_proof: None,
            remote_identity: None,
        };
        if record.local.as_ref().is_some_and(|expected| expected != &local) {
            return Err(invalid());
        }
        record.local = Some(local);
        record.verify(bytes)?;
        let name = &record.name;
        let _lock = self.lock(name)?;
        let versions = self.versions(name)?;
        record.sequence = versions
            .iter()
            .map(|v| v.record.sequence)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(invalid)?;
        let dir_name = record.directory()?;
        let root = self.versions_dir(name);
        let dir = root.join(&dir_name);
        let files = templates
            .iter()
            .map(|f| dir.join("package").join(f.name()))
            .collect();
        if !dir.try_exists().map_err(CompileError::io("check version"))? {
            let staging = tempfile::tempdir_in(&root).map_err(CompileError::io("stage version"))?;
            let file = staging.path().join(&record.file);
            if executable {
                harw_agent_artifact::write_executable(&file, bytes)?;
            } else {
                fs::write(&file, bytes).map_err(CompileError::io("stage artifact"))?;
            }
            if let Some(profile) = package {
                crate::backend::package::write_package(profile, staging.path())?;
            }
            let json = serde_json::to_vec_pretty(&record).map_err(|_| invalid())?;
            fs::write(staging.path().join(BUILD_RECORD_FILE), json)
                .map_err(CompileError::io("stage receipt"))?;
            switch::sync_staged(staging.path(), &record)?;
            fs::rename(staging.path(), &dir).map_err(CompileError::io("publish version"))?;
            switch::sync_dir(&root)?;
        }
        let mut installed = self.read_version(name, &dir_name)?;
        if installed.record.local != record.local {
            return Err(invalid());
        }
        if make_current {
            self.promote(&installed)?;
            installed.current = true;
        }
        Ok((installed, files))
    }

    /// Names with at least one installed version, sorted.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        let Ok(read_dir) = std::fs::read_dir(self.root.join(VERSIONS_DIR)) else {
            return Vec::new();
        };
        let mut names: Vec<String> = read_dir
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        names.sort();
        names
    }

    /// The current version's directory name, if any.
    #[must_use]
    pub fn current_dir_name(&self, name: &str) -> Option<String> {
        self.current(name).map(|v| v.dir_name)
    }

    fn read_record(&self, name: &str, dir_name: &str) -> Result<InstalledVersion, CompileError> {
        check_name(name)?;
        check_name(dir_name)?;
        let dir = self.versions_dir(name).join(dir_name);
        let path = dir.join(BUILD_RECORD_FILE);
        if !fs::symlink_metadata(self.root.join(VERSIONS_DIR)).is_ok_and(|m| m.is_dir())
            || !fs::symlink_metadata(self.versions_dir(name)).is_ok_and(|m| m.is_dir())
            || !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
            || !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
        {
            return Err(invalid());
        }
        let bytes = fs::read(path).map_err(CompileError::io("read build record"))?;
        let record: BuildRecord = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if record.name != name || record.directory()? != dir_name
            || !(record.executable()
                || (record.backend == "artifact-only" && record.file == format!("{name}.harwa")))
        {
            return Err(invalid());
        }
        Ok(InstalledVersion {
            current: false,
            file: dir.join(&record.file),
            dir,
            dir_name: dir_name.to_owned(),
            record,
        })
    }

    fn read_version(&self, name: &str, dir_name: &str) -> Result<InstalledVersion, CompileError> {
        let version = self.read_record(name, dir_name)?;
        let bytes = read_file(&version.file, version.record.executable())?;
        version.record.verify(&bytes)?;
        if let Some(local) = &version.record.local {
            let package = version.dir.join("package");
            for (file, digest) in &local.package {
                check_name(file)?;
                if !fs::symlink_metadata(&package).is_ok_and(|m| m.is_dir()) {
                    return Err(invalid());
                }
                let bytes = read_file(&package.join(file), false)?;
                if ArtifactDigest::of(&bytes).to_hex() != *digest {
                    return Err(invalid());
                }
            }
        }
        Ok(version)
    }

    fn steady_state(&self, name: &str) -> Result<Option<InstalledVersion>, CompileError> {
        let marker = self.versions_dir(name).join(CURRENT_MARKER);
        let link = self.link(name);
        let absent = |path: &Path| fs::symlink_metadata(path)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        if absent(&marker) && absent(&link) {
            return Ok(None);
        }
        if !fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file()) {
            return Err(invalid());
        }
        let text = fs::read_to_string(marker).map_err(CompileError::io("read current marker"))?;
        let mut current = self.read_version(name, text.trim())?;
        if !current.record.executable() {
            return Err(invalid());
        }
        self.check_link(&current, &link)?;
        current.current = true;
        Ok(Some(current))
    }

    fn check_link(&self, version: &InstalledVersion, link: &Path) -> Result<(), CompileError> {
        if let Ok(target) = fs::read_link(link) {
            if self.root.join(target) != version.file {
                return Err(invalid());
            }
        } else if read_file(link, true)? != read_file(&version.file, true)? {
            return Err(invalid());
        }
        Ok(())
    }

    /// Every installed version of `name`, oldest first.
    ///
    /// # Errors
    /// Never for a missing directory (empty list); [`CompileError::Io`] if
    /// the directory cannot be listed.
    pub fn versions(&self, name: &str) -> Result<Vec<InstalledVersion>, CompileError> {
        check_name(name)?;
        let root = self.versions_dir(name);
        let read_dir = match std::fs::read_dir(&root) {
            Ok(read_dir) => read_dir,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(CompileError::Io {
                    context: format!("list {}", root.display()),
                    source: error,
                });
            }
        };
        let current = self.active(name)?;
        let mut versions: Vec<InstalledVersion> = read_dir
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let dir_name = entry.file_name().into_string().ok()?;
                if let Some(active) = &current
                    && active.dir_name == dir_name
                {
                    return Some(active.clone());
                }
                self.read_record(name, &dir_name).ok()
            })
            .collect();
        versions.sort_by(|a, b| {
            a.record
                .sequence
                .cmp(&b.record.sequence)
                .then_with(|| a.record.built_at_unix.cmp(&b.record.built_at_unix))
                .then_with(|| a.dir_name.cmp(&b.dir_name))
        });
        Ok(versions)
    }

    /// The current version of `name`.
    #[must_use]
    pub fn current(&self, name: &str) -> Option<InstalledVersion> {
        self.active(name).ok().flatten()
    }

    /// Switches `~/.harw/bin/<name>` to the version `selector` names: a
    /// directory name, a definition version (if unique) or a digest prefix
    /// (at least 4 hex characters). Restore is limited to verified binaries of
    /// the same definition with no decrease in definition or compiler version.
    ///
    /// # Errors
    /// [`CompileError::Other`] if nothing or more than one version matches.
    pub fn use_version(
        &self,
        name: &str,
        selector: &str,
    ) -> Result<InstalledVersion, CompileError> {
        let _lock = self.lock(name)?;
        let versions = self.versions(name)?;
        if versions.is_empty() {
            return Err(CompileError::Other(format!(
                "`{name}` has no installed versions (build it with `harw agent build {name}`)"
            )));
        }
        let exact: Vec<&InstalledVersion> = versions
            .iter()
            .filter(|version| version.dir_name == selector)
            .collect();
        let matches: Vec<&InstalledVersion> = if exact.is_empty() {
            let selector_lower = selector.to_ascii_lowercase();
            let by_digest =
                selector_lower.len() >= 4 && selector_lower.chars().all(|c| c.is_ascii_hexdigit());
            versions
                .iter()
                .filter(|version| version.record.selectable())
                .filter(|version| {
                    version.record.version == selector
                        || (by_digest
                            && version.record.artifact_digest.starts_with(&selector_lower))
                })
                .collect()
        } else {
            exact
        };
        match matches.as_slice() {
            [one] => {
                let chosen = (*one).clone();
                if !chosen.record.executable() {
                    return Err(CompileError::Other(format!(
                        "`{}` is an artifact-only build and cannot be the current binary",
                        chosen.dir_name
                    )));
                }
                let chosen = self.read_version(name, &chosen.dir_name)?;
                self.promote(&chosen)?;
                Ok(InstalledVersion {
                    current: true,
                    ..chosen
                })
            }
            [] => Err(CompileError::Other(format!(
                "no version of `{name}` matches `{selector}`; installed: {}",
                versions
                    .iter()
                    .map(|version| version.dir_name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
            many => Err(CompileError::Other(format!(
                "`{selector}` matches several versions of `{name}`: {}; name one directly",
                many.iter()
                    .map(|version| version.dir_name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    /// Points `~/.harw/bin/<name>` at `.versions/<name>/<dir_name>/<name>`.
    ///
    /// # Description
    /// A relative symlink is created under a temporary name and renamed over
    /// the link (atomic on POSIX). Where symlinks are unavailable, the file
    /// is copied to a temporary name and renamed. The marker file
    /// `.versions/<name>/current` mirrors the committed choice. A failure
    /// after the executable rename can leave a journal for the next writer.
    ///
    /// # Errors
    /// [`CompileError::Io`] on failure.
    pub fn set_current(&self, name: &str, dir_name: &str) -> Result<(), CompileError> {
        let _lock = self.lock(name)?;
        self.promote(&self.read_version(name, dir_name)?)
    }

    /// Removes old versions of `name`, keeping the current one plus the
    /// `keep` most recent others.
    ///
    /// # Errors
    /// [`CompileError::Io`] if a directory cannot be removed.
    pub fn prune_versions(
        &self,
        name: &str,
        keep: usize,
        dry_run: bool,
    ) -> Result<Vec<RemovedVersion>, CompileError> {
        let _lock = if dry_run { None } else { Some(self.lock(name)?) };
        let versions = self.versions(name)?;
        let mut others: Vec<&InstalledVersion> =
            versions.iter().filter(|version| !version.current).collect();
        // Newest first; everything after the first `keep` goes.
        others.sort_by(|a, b| {
            b.record
                .sequence
                .cmp(&a.record.sequence)
                .then_with(|| b.record.built_at_unix.cmp(&a.record.built_at_unix))
                .then_with(|| b.dir_name.cmp(&a.dir_name))
        });
        let mut removed = Vec::new();
        for version in others.into_iter().skip(keep) {
            let bytes = crate::cache::dir_size(&version.dir);
            if !dry_run {
                std::fs::remove_dir_all(&version.dir).map_err(CompileError::io(format!(
                    "remove {}",
                    version.dir.display()
                )))?;
            }
            removed.push(RemovedVersion {
                name: name.to_owned(),
                dir_name: version.dir_name.clone(),
                bytes,
            });
        }
        Ok(removed)
    }
}

fn read_file(path: &Path, executable: bool) -> Result<Vec<u8>, CompileError> {
    let metadata = fs::symlink_metadata(path).map_err(CompileError::io("check installed file"))?;
    if !metadata.is_file() {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if executable && metadata.permissions().mode() & 0o100 == 0 {
            return Err(invalid());
        }
    }
    #[cfg(not(unix))]
    let _ = executable;
    fs::read(path).map_err(CompileError::io("read installed file"))
}

#[cfg(unix)]
fn make_symlink(target: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(target, link).is_ok()
}

#[cfg(not(unix))]
fn make_symlink(_target: &Path, _link: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name: &str, version: &str, digest: &str, at: i64) -> BuildRecord {
        BuildRecord {
            schema: BUILD_RECORD_SCHEMA.to_owned(),
            name: name.to_owned(),
            definition_id: format!("acme.agent.{name}@1"),
            version: version.to_owned(),
            artifact_digest: digest.to_owned(),
            executable_digest: None,
            snapshot: "00".repeat(32),
            source_snapshot: "11".repeat(32),
            interfaces: vec!["cli".to_owned()],
            harw_version: crate::env::HARW_VERSION.to_owned(),
            built_at: format!("t{at}"),
            built_at_unix: at,
            sequence: 0,
            backend: "artifact".to_owned(),
            target: "x86_64-unknown-linux-gnu".to_owned(),
            file: name.to_owned(),
            local: None,
        }
    }

    #[test]
    fn installed_binary_is_bound_to_the_full_image_and_target() {
        let mut built = record("demo", "1.0.0", "aa", 0);
        let bound = |r: &BuildRecord, bytes: &[u8]| {
            r.matches_binary("x86_64-unknown-linux-gnu", "acme.agent.demo@1", "aa", bytes)
        };
        assert!(!bound(&built, b"runner"));
        built.executable_digest = Some(harw_agent_artifact::ArtifactDigest::of(b"runner").to_hex());
        assert!(!bound(&built, b"runner"));
        built.local = Some(LocalIdentity {
            file_blake3: ArtifactDigest::of(b"wrong").to_hex(),
            package: Vec::new(),
            source_revision: None,
            runtime_proof: None,
            remote_identity: None,
        });
        assert!(!bound(&built, b"runner"));
        if let Some(local) = &mut built.local {
            local.file_blake3 = ArtifactDigest::of(b"runner").to_hex();
        }
        assert!(bound(&built, b"runner"));
        let mut legacy = built.clone();
        legacy.schema = LEGACY_SCHEMA.to_owned();
        assert!(!bound(&legacy, b"runner"));
        legacy.local = None;
        assert!(bound(&legacy, b"runner"));
        assert!(!legacy.selectable());
        legacy.executable_digest = None;
        assert!(!bound(&legacy, b"runner"));
        assert!(!bound(&built, b"swapped"));
        assert!(!built.matches_binary(&built.target, "wrong", "aa", b"runner"));
        assert!(!built.matches_binary(&built.target, &built.definition_id, "bb", b"runner"));
        built.target.push('x');
        assert!(!bound(&built, b"runner"));
    }
}
