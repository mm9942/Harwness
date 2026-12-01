//! An attempt-private, immutable snapshot of an explicitly selected project subset.

use std::{
    collections::BTreeSet,
    fs::{self, File, Metadata},
    io::{self, Read as _, Write as _},
    os::{
        fd::AsFd as _,
        unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _},
    },
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use harw_authority::{Permission, SandboxSpec};
use harw_core::child_backend::{ChildProjectGrant, ChildProjectRoot, ChildRunSpec};
use harw_fsutil::{OpenMode, open_beneath, open_dir_anchor_nofollow};
use harw_types::{ContentDigest, SessionId, ToolCallId, TurnId, cancel::CancelToken};
use serde::{Deserialize, Serialize};

const MAX_FILES: usize = 32;
const MAX_FILE_BYTES: u64 = 64 * 1024;
const MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PATH_BYTES: usize = 256;
const VIEW_VERSION: u8 = 1;
const SNAPSHOT_DIR: &str = "project-snapshot";

fn refuse(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, reason)
}

fn validate_relative(name: &str) -> io::Result<&Path> {
    let path = Path::new(name);
    if name.is_empty()
        || name.len() > MAX_PATH_BYTES
        || name.contains(['\\', '\0'])
        || harw_memory::file_index::is_secret_path(name)
        || name.split('/').any(|segment| {
            segment.is_empty()
                || segment.starts_with('.')
                || matches!(
                    segment.to_ascii_lowercase().as_str(),
                    "providers" | "config" | "config.toml" | "auth.toml" | "tokens.json"
                )
        })
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(refuse(
            "project export requires an unprotected relative file path",
        ));
    }
    Ok(path)
}

fn open_root(root: &Path) -> io::Result<File> {
    let anchor = open_dir_anchor_nofollow(Path::new("/"))?;
    let relative = root
        .strip_prefix("/")
        .map_err(|_| refuse("workspace root is not absolute"))?;
    let opened = open_beneath(anchor.as_fd(), relative, OpenMode::read_only())?;
    if !opened.metadata()?.is_dir() {
        return Err(refuse("workspace root is not a directory"));
    }
    Ok(opened)
}

fn same_inode(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

fn check_root_epoch(root: &Path, pinned: &File) -> io::Result<()> {
    if !same_inode(&open_root(root)?.metadata()?, &pinned.metadata()?) {
        return Err(refuse("project export root changed"));
    }
    Ok(())
}

/// Pins the actual assembled sandbox's read-authorized workspace.
pub(crate) fn pin_project_root(sandbox: &SandboxSpec) -> io::Result<ChildProjectRoot> {
    if !sandbox.permissions().contains(Permission::ReadWorkspace) {
        return Err(refuse(
            "project export requires the parent's workspace read authority",
        ));
    }
    let workspace = sandbox.workspace().clone();
    let directory = open_root(workspace.canonical_root())?;
    Ok(ChildProjectRoot {
        workspace,
        directory: Arc::new(directory),
    })
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerProjectPolicy {
    files: Vec<String>,
    read: Option<String>,
}

impl WorkerProjectPolicy {
    /// Parses explicit deployment paths and the optional exact direct read.
    ///
    /// # Errors
    /// Malformed configuration, protected paths or unsupported path sets.
    pub fn parse(raw: &str) -> io::Result<Self> {
        if raw.len() > 16 * 1024 {
            return Err(refuse("project export policy is too large"));
        }
        let policy: Self =
            serde_json::from_str(raw).map_err(|_| refuse("invalid project export policy"))?;
        let names = validate_names(policy.files.iter().map(String::as_str))?;
        if policy
            .read
            .as_deref()
            .is_some_and(|read| !names.contains(read))
        {
            return Err(refuse("direct project read must name an exported file"));
        }
        Ok(policy)
    }

    /// The deployment owner's exact direct tool input, when explicitly set.
    #[must_use]
    pub fn read(&self) -> Option<&str> {
        self.read.as_deref()
    }
}

fn validate_names<'a>(names: impl Iterator<Item = &'a str>) -> io::Result<BTreeSet<&'a str>> {
    let mut unique = BTreeSet::new();
    for name in names {
        validate_relative(name)?;
        if !unique.insert(name) || unique.len() > MAX_FILES {
            return Err(refuse("duplicate or excessive project export paths"));
        }
    }
    if unique.is_empty() {
        return Err(refuse("project export requires at least one file"));
    }
    Ok(unique)
}

#[derive(Debug, Eq, PartialEq)]
struct FileEpoch {
    device: u64,
    inode: u64,
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileEpoch {
    fn read(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > MAX_FILE_BYTES {
            return Err(refuse("project export file type or size is unsupported"));
        }
        Ok(Self {
            device: meta.dev(),
            inode: meta.ino(),
            bytes: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

fn open_source(root: &File, name: &str, root_device: u64) -> io::Result<File> {
    let file = open_beneath(
        root.as_fd(),
        validate_relative(name)?,
        OpenMode::read_only(),
    )?;
    if FileEpoch::read(&file)?.device != root_device {
        return Err(refuse("project export file crosses the pinned filesystem"));
    }
    Ok(file)
}

fn check_source_epoch(
    root: &File,
    name: &str,
    epoch: &FileEpoch,
    root_device: u64,
) -> io::Result<()> {
    if FileEpoch::read(&open_source(root, name, root_device)?)? != *epoch {
        return Err(refuse("project export file changed during staging"));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SnapshotEntry {
    path: String,
    bytes: u64,
    digest: ContentDigest,
}

/// Source-qualified package description on the authenticated worker channel.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerProjectOffer {
    version: u8,
    source: ContentDigest,
    package: ContentDigest,
    child: SessionId,
    read: Option<String>,
    files: Vec<SnapshotEntry>,
}

fn package_digest(
    source: &ContentDigest,
    child: &SessionId,
    read: Option<&str>,
    files: &[SnapshotEntry],
) -> io::Result<ContentDigest> {
    Ok(ContentDigest::of(&serde_json::to_vec(&(
        "harw.worker.project.v1",
        source,
        child,
        read,
        files,
    ))?))
}

struct StagedEntry {
    entry: SnapshotEntry,
    epoch: FileEpoch,
}

/// The pending project snapshot remains owned by the native job launch.
pub struct WorkerProjectSnapshot {
    grant: ChildProjectGrant,
    files: Vec<StagedEntry>,
    read: Option<String>,
}

impl WorkerProjectSnapshot {
    /// Stages the exact approved files once, into the job's private stage.
    ///
    /// # Errors
    /// Lineage, current authority, source identity or byte bounds differ.
    pub fn stage(
        grant: ChildProjectGrant,
        spec: &ChildRunSpec,
        policy: &WorkerProjectPolicy,
        staging: &Path,
    ) -> io::Result<Self> {
        if !grant.is_current()
            || spec.cancel.is_cancelled()
            || grant.parent != spec.parent
            || grant.child != spec.child
            || grant.role != spec.agent_id
            || !spec.rights.tools.contains("fs.read")
        {
            return Err(refuse(
                "project export is outside the current child admission",
            ));
        }
        let source = &grant.root.directory;
        let root = grant.root.workspace.canonical_root();
        check_root_epoch(root, source)?;
        let device = source.metadata()?.dev();
        let destination = staging.join(SNAPSHOT_DIR);
        fs::DirBuilder::new().mode(0o700).create(&destination)?;

        let names = validate_names(policy.files.iter().map(String::as_str))?;
        let mut total = 0;
        let mut files = Vec::with_capacity(names.len());
        for name in names {
            if !grant.is_current() || spec.cancel.is_cancelled() {
                return Err(refuse("project export admission ended"));
            }
            let mut file = open_source(source, name, device)?;
            let epoch = FileEpoch::read(&file)?;
            total += epoch.bytes;
            if total > MAX_TOTAL_BYTES {
                return Err(refuse("project export exceeds its package limit"));
            }
            let mut bytes = Vec::new();
            (&mut file)
                .take(MAX_FILE_BYTES + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() as u64 != epoch.bytes || FileEpoch::read(&file)? != epoch {
                return Err(refuse("project export file changed during staging"));
            }
            check_source_epoch(source, name, &epoch, device)?;
            let path = destination.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o400)
                .open(&path)?
                .write_all(&bytes)?;
            files.push(StagedEntry {
                entry: SnapshotEntry {
                    path: name.to_owned(),
                    bytes: epoch.bytes,
                    digest: ContentDigest::of(&bytes),
                },
                epoch,
            });
        }
        let snapshot = Self {
            grant,
            files,
            read: policy.read.clone(),
        };
        snapshot.check_current()?;
        Ok(snapshot)
    }

    /// Revalidates that the original source can still authorize this offer.
    ///
    /// # Errors
    /// The admission, pinned root or any selected file changed.
    pub fn check_current(&self) -> io::Result<()> {
        if !self.grant.is_current() {
            return Err(refuse("project export admission ended"));
        }
        let source = &self.grant.root.directory;
        let root = self.grant.root.workspace.canonical_root();
        check_root_epoch(root, source)?;
        let device = source.metadata()?.dev();
        for file in &self.files {
            check_source_epoch(source, &file.entry.path, &file.epoch, device)?;
        }
        Ok(())
    }

    /// Creates the exact job-qualified package for the authenticated worker.
    ///
    /// # Errors
    /// The source or current child admission changed.
    pub fn offer(&self, job: &harw_tool_job::JobStatus) -> io::Result<WorkerProjectOffer> {
        self.check_current()?;
        if job.meta.owner.session != self.grant.parent.as_str()
            || !matches!(job.meta.origin.as_ref(),
                Some(harw_tool_job::ManagedJobOrigin::AgentChild { child_session_id })
                    if child_session_id == self.grant.child.as_str())
        {
            return Err(refuse(
                "project snapshot does not match the live job lineage",
            ));
        }
        let root = self.grant.root.directory.metadata()?;
        let source = ContentDigest::of(&serde_json::to_vec(&(
            "harw.worker.project.source.v1",
            &job.meta.harw_instance,
            &job.meta.job_id,
            self.grant.root.workspace.reference(),
            root.dev(),
            root.ino(),
        ))?);
        let files = self
            .files
            .iter()
            .map(|file| file.entry.clone())
            .collect::<Vec<_>>();
        let package = package_digest(&source, &self.grant.child, self.read.as_deref(), &files)?;
        Ok(WorkerProjectOffer {
            version: VIEW_VERSION,
            source,
            package,
            child: self.grant.child.clone(),
            read: self.read.clone(),
            files,
        })
    }

    /// Exact owner explicitly selected direct read.
    #[must_use]
    pub fn read(&self) -> Option<&str> {
        self.read.as_deref()
    }
}

pub(crate) struct MountedWorkerProject {
    root: PathBuf,
    directory: File,
    offer: WorkerProjectOffer,
}

impl MountedWorkerProject {
    pub(crate) fn verify(offer: WorkerProjectOffer) -> io::Result<Self> {
        harw_node_transport::workload_ipc::verify_worker_isolation().map_err(io::Error::other)?;
        Self::verify_in(offer, &std::env::current_dir()?)
    }

    fn verify_in(offer: WorkerProjectOffer, staging: &Path) -> io::Result<Self> {
        let paths = validate_names(offer.files.iter().map(|file| file.path.as_str()))?;
        if offer.version != VIEW_VERSION
            || offer
                .read
                .as_deref()
                .is_some_and(|read| !paths.contains(read))
            || package_digest(
                &offer.source,
                &offer.child,
                offer.read.as_deref(),
                &offer.files,
            )? != offer.package
        {
            return Err(refuse("worker project manifest is invalid"));
        }
        let root = staging.join(SNAPSHOT_DIR);
        let directory = open_root(&root)?;
        let device = directory.metadata()?.dev();
        let mut total = 0u64;
        for entry in &offer.files {
            if entry.bytes > MAX_FILE_BYTES {
                return Err(refuse("worker project snapshot exceeds its file limit"));
            }
            total += entry.bytes;
            if total > MAX_TOTAL_BYTES {
                return Err(refuse("worker project snapshot exceeds its package limit"));
            }
            let mut file = open_source(&directory, &entry.path, device)?;
            let mut bytes = Vec::new();
            (&mut file)
                .take(MAX_FILE_BYTES + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() as u64 != entry.bytes || ContentDigest::of(&bytes) != entry.digest {
                return Err(refuse("worker project snapshot does not match its offer"));
            }
        }
        // The only children of the owner-created stage are these files.
        // Check the local snapshot has the exact advertised leaf set.
        let mut stack = vec![root.clone()];
        let allowed = offer
            .files
            .iter()
            .map(|file| root.join(&file.path))
            .collect::<BTreeSet<_>>();
        let mut seen = 0;
        while let Some(dir) = stack.pop() {
            for item in fs::read_dir(dir)? {
                let item = item?;
                let kind = item.file_type()?;
                let path = item.path();
                if kind.is_dir() && allowed.iter().any(|file| file.starts_with(&path)) {
                    stack.push(path);
                } else if kind.is_file() && allowed.contains(&path) {
                    seen += 1;
                } else {
                    return Err(refuse("worker project snapshot contains an unlisted entry"));
                }
            }
        }
        if seen != allowed.len() {
            return Err(refuse("worker project snapshot is incomplete"));
        }
        Ok(Self {
            root,
            directory,
            offer,
        })
    }

    pub(crate) fn root(&self) -> io::Result<&Path> {
        check_root_epoch(&self.root, &self.directory)?;
        Ok(&self.root)
    }

    pub(crate) async fn read_text(&self, name: &str, cancel: CancelToken) -> io::Result<String> {
        use harw_tools::{ToolCall, ToolExecutionContext, ToolExecutor as _, ToolName, ToolOutput};

        validate_relative(name)?;
        if cancel.is_cancelled() || self.offer.read.as_deref() != Some(name) {
            return Err(refuse("project read is outside the live snapshot"));
        }
        let root = self.root()?;
        let sandbox = crate::sandbox::root_sandbox_with_permissions(
            crate::EntryKind::CompiledAgent,
            root,
            harw_authority::NetworkScope::empty(),
            harw_authority::PermissionSet::from_policy([Permission::ReadWorkspace]),
        )
        .map_err(io::Error::other)?;
        let ctx = ToolExecutionContext::new(self.offer.child.clone(), TurnId::new(), sandbox)
            .with_cancel(cancel.clone());
        let call = ToolCall {
            id: ToolCallId::from_str("worker-project-read"),
            name: ToolName::new("fs.read"),
            arguments: serde_json::json!({ "path": name, "max_bytes": MAX_FILE_BYTES }),
        };
        let executor = harw_tool_fs::FsReadExecutor {
            max_bytes: MAX_FILE_BYTES,
        };
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(refuse("project read admission ended")),
            result = executor.execute(&ctx, &call) => result.map_err(io::Error::other)?,
        };
        if cancel.is_cancelled() {
            return Err(refuse("project read admission ended"));
        }
        match result {
            ToolOutput::Text { content } => Ok(content),
            _ => Err(refuse("project snapshot text read failed")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_and_nonrelative_paths_are_refused_in_the_export_policy() {
        for path in [
            "../outside",
            "/absolute",
            "a//b",
            "a/./b",
            "dir/.env",
            ".git/config",
            "private/auth.toml",
            "host.pem",
            "providers/acme.toml",
        ] {
            assert!(validate_relative(path).is_err(), "{path}");
        }
        assert!(validate_relative("docs/start.txt").is_ok());
        assert!(
            WorkerProjectPolicy::parse(r#"{"files":["docs/start.txt"],"read":"not-listed.txt"}"#)
                .is_err()
        );
    }

    #[test]
    fn pinned_snapshot_refuses_symlinks_and_source_replacement() -> TestResult {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("source");
        std::fs::create_dir(&root)?;
        std::fs::write(root.join("allowed.txt"), b"original")?;
        std::fs::write(temp.path().join("outside.txt"), b"not exported")?;
        symlink(temp.path().join("outside.txt"), root.join("alias.txt"))?;
        let pin = open_root(&root)?;
        let metadata = pin.metadata()?;
        assert!(open_source(&pin, "alias.txt", metadata.dev()).is_err());
        fs::hard_link(temp.path().join("outside.txt"), root.join("hardlink.txt"))?;
        assert!(open_source(&pin, "hardlink.txt", metadata.dev()).is_err());
        let file = open_source(&pin, "allowed.txt", metadata.dev())?;
        let original = FileEpoch::read(&file)?;
        std::fs::rename(root.join("allowed.txt"), root.join("old.txt"))?;
        std::fs::write(root.join("allowed.txt"), b"replacement")?;
        assert!(check_source_epoch(&pin, "allowed.txt", &original, metadata.dev()).is_err());
        std::fs::rename(&root, temp.path().join("old-source"))?;
        std::fs::create_dir(&root)?;
        assert!(check_root_epoch(&root, &pin).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn verifies_exact_snapshot_reads_only_the_selected_file_and_fences_retirement()
    -> TestResult {
        use harw_types::cancel::CancelReason;
        let temp = tempfile::tempdir()?;
        let root = temp.path().join(SNAPSHOT_DIR);
        fs::create_dir(&root)?;
        fs::write(root.join("allowed.txt"), b"known worker read\n")?;
        fs::write(root.join("other.txt"), b"not the selected direct read")?;
        let entries = [
            ("allowed.txt", "known worker read\n"),
            ("other.txt", "not the selected direct read"),
        ]
        .into_iter()
        .map(|(path, text)| SnapshotEntry {
            path: path.into(),
            bytes: text.len() as u64,
            digest: ContentDigest::of(text.as_bytes()),
        })
        .collect::<Vec<_>>();
        let source = ContentDigest::of(b"fixture exact attempt");
        let child = SessionId::new();
        let package = package_digest(&source, &child, Some("allowed.txt"), &entries)?;
        let offer = WorkerProjectOffer {
            version: VIEW_VERSION,
            source,
            package,
            child,
            read: Some("allowed.txt".to_owned()),
            files: entries,
        };

        fs::write(root.join("unlisted.txt"), b"outside allowlist")?;
        assert!(MountedWorkerProject::verify_in(offer.clone(), temp.path()).is_err());
        fs::remove_file(root.join("unlisted.txt"))?;
        let mounted = MountedWorkerProject::verify_in(offer.clone(), temp.path())?;
        let live = CancelToken::new();
        assert_eq!(
            mounted.read_text("allowed.txt", live.clone()).await?,
            "known worker read\n"
        );
        assert!(mounted.read_text("other.txt", live.clone()).await.is_err());
        assert!(
            mounted
                .read_text("../source.txt", live.clone())
                .await
                .is_err()
        );
        live.cancel(CancelReason::LeaseLost);
        assert!(mounted.read_text("allowed.txt", live).await.is_err());
        fs::write(root.join("allowed.txt"), b"changed")?;
        assert!(MountedWorkerProject::verify_in(offer, temp.path()).is_err());
        Ok(())
    }

    type TestResult = Result<(), Box<dyn std::error::Error>>;
}
