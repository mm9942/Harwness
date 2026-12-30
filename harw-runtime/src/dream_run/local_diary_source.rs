//! Descriptor-bound local Diary source. This is intentionally not a new
//! public read API. The actual Dream owner must still install an exact
//! source grant and bind one original job lease before entering here.
//! No operator-only helper, directory enumeration, fallback or write.

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::{Component, Path, PathBuf},
};
use harw_fsutil::{OpenMode, ensure_owned_directory, ensure_private_regular,
    open_beneath, open_dir_at, open_dir_nofollow, same_file_at};
use harw_knowledge::{AgentId, AgentRoleRef, OriginProjectId};
use harw_knowledge::diary::density_projection::{
    DiaryDensityFeatures, DiaryDensitySelector, DiaryProjectionError,
    check_admitted_markdown, project_admitted_day, validate_selector,
};
use harw_types::ContentDigest;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DiaryCustodyError {
    Denied,
    Unavailable,
    Changed,
    BudgetExceeded,
    Projection(DiaryProjectionError),
}

/// An independently selected exact owner/day/project/reader for one local
/// observation. The binding is the original admission, not a model response.
pub(super) struct DiarySourceSelection {
    pub(super) binding: ContentDigest,
    pub(super) agent: AgentId,
    pub(super) date: String,
    pub(super) project: OriginProjectId,
    pub(super) reader: AgentRoleRef,
    pub(super) max_rows: u16,
    pub(super) max_bytes_per_file: usize,
}

impl DiarySourceSelection {
    fn selector(&self) -> DiaryDensitySelector<'_> {
        DiaryDensitySelector {
            agent: &self.agent, date: &self.date, project: &self.project,
            reader_role: &self.reader, max_rows: self.max_rows,
            max_bytes_per_file: self.max_bytes_per_file,
        }
    }
}

/// Source identifiers and exact revision remain with the host. A model
/// receives only the typed anonymous input, not this custody object.
pub(super) struct DiarySourceSnapshot {
    pub(super) revision: ContentDigest,
    pub(super) input: DiaryDensityFeatures,
}

type Result<T> = std::result::Result<T, DiaryCustodyError>;

/// The root is opened from '/' without following any component. Reopening
/// from the original anchor ensures that moving or substituting a directory
/// does not silently redirect the source.
pub(super) struct LocalDiaryCustody {
    anchor: File,
    relative: PathBuf,
    root: File,
    selection: DiarySourceSelection,
}

fn io_error(error: std::io::Error) -> DiaryCustodyError {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => DiaryCustodyError::Denied,
        _ => DiaryCustodyError::Unavailable,
    }
}

fn identity(file: &File) -> Result<(u64, u64)> {
    let meta = file.metadata().map_err(io_error)?;
    Ok((meta.dev(), meta.ino()))
}

fn owned_dir(dir: &File) -> Result<()> {
    ensure_owned_directory(dir).map_err(io_error)
}

fn private_file(file: &File) -> Result<()> {
    ensure_private_regular(file).map_err(io_error)?;
    if file.metadata().map_err(io_error)?.nlink() != 1 {
        return Err(DiaryCustodyError::Denied);
    }
    Ok(())
}

fn guard(live: &mut impl FnMut() -> bool) -> Result<()> {
    if live() { Ok(()) } else { Err(DiaryCustodyError::Denied) }
}

fn exact_child(parent: &File, name: &Path, child: &File) -> Result<()> {
    if !same_file_at(parent.as_fd(), name, child).map_err(io_error)? {
        return Err(DiaryCustodyError::Changed);
    }
    Ok(())
}

fn bounded_read(file: &mut File, limit: usize, live: &mut impl FnMut() -> bool) -> Result<Vec<u8>> {
    guard(live)?;
    private_file(file)?;
    if file.metadata().map_err(io_error)?.len() > limit as u64 {
        return Err(DiaryCustodyError::BudgetExceeded);
    }
    file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        guard(live)?;
        let remaining = limit.saturating_sub(buffer.len()) + 1;
        let width = remaining.min(chunk.len());
        let count = file.read(&mut chunk[..width]).map_err(io_error)?;
        if count == 0 { break; }
        if buffer.len() + count > limit { return Err(DiaryCustodyError::BudgetExceeded); }
        buffer.extend_from_slice(&chunk[..count]);
    }
    private_file(file)?;
    guard(live)?;
    Ok(buffer)
}

impl LocalDiaryCustody {
    /// Called only by the independent owner, after authorizing this exact
    /// selection. The callback must recheck the same original admission;
    /// a constant predicate is not a valid production authorization.
    pub(super) fn pin(root: &Path, selection: DiarySourceSelection,
        mut live: impl FnMut() -> bool) -> Result<Self> {
        guard(&mut live)?;
        validate_selector(&selection.selector()).map_err(DiaryCustodyError::Projection)?;
        if selection.binding.as_bytes() == &[0;32] { return Err(DiaryCustodyError::Denied); }
        let relative = root.strip_prefix("/").map_err(|_| DiaryCustodyError::Denied)?;
        if relative.as_os_str().is_empty()
            || relative.components().any(|c| !matches!(c, Component::Normal(_))) {
            return Err(DiaryCustodyError::Denied);
        }
        let anchor = File::from(open_dir_nofollow(Path::new("/")).map_err(io_error)?);
        guard(&mut live)?;
        let opened = open_beneath(anchor.as_fd(), relative, OpenMode::read_only()).map_err(io_error)?;
        owned_dir(&opened)?;
        let custody = Self { anchor, relative: relative.to_owned(), root: opened, selection };
        custody.current_root(&mut live)?;
        Ok(custody)
    }

    fn current_root(&self, live: &mut impl FnMut() -> bool) -> Result<()> {
        guard(live)?;
        let current = open_beneath(self.anchor.as_fd(), &self.relative, OpenMode::read_only()).map_err(io_error)?;
        owned_dir(&current)?;
        owned_dir(&self.root)?;
        if identity(&current)? != identity(&self.root)? { return Err(DiaryCustodyError::Changed); }
        guard(live)
    }

    /// Read only the exact selected pair. Every raw byte stays inside this
    /// trusted host method; only fixed, typed aggregates escape. The pair is
    /// read back through the same file descriptors, and all ancestors and
    /// entries must still point to those descriptors. The revision is a
    /// host-side comparison key, never a model feature.
    pub(super) fn read(&self, mut live: impl FnMut() -> bool) -> Result<DiarySourceSnapshot> {
        self.current_root(&mut live)?;
        let diary_name = Path::new("diary");
        let agent_name = Path::new(self.selection.agent.as_str());
        let diary = open_dir_at(self.root.as_fd(), diary_name).map_err(io_error)?;
        owned_dir(&diary)?;
        guard(&mut live)?;
        let agent = open_dir_at(diary.as_fd(), agent_name).map_err(io_error)?;
        owned_dir(&agent)?;
        let md_name = PathBuf::from(format!("{}.md", self.selection.date));
        let log_name = PathBuf::from(format!("{}.jsonl", self.selection.date));
        let current_ancestry = |live: &mut _| -> Result<()> {
            self.current_root(live)?;
            owned_dir(&diary)?;
            owned_dir(&agent)?;
            exact_child(&self.root, diary_name, &diary)?;
            exact_child(&diary, agent_name, &agent)?;
            guard(live)
        };
        current_ancestry(&mut live)?;
        let mut md = open_beneath(agent.as_fd(), &md_name, OpenMode::read_only()).map_err(io_error)?;
        let limit = self.selection.max_bytes_per_file;
        let markdown = bounded_read(&mut md, limit, &mut live)?;
        // A nonmatching role, owner or day fails before opening the log.
        check_admitted_markdown(&self.selection.selector(), &markdown)
            .map_err(DiaryCustodyError::Projection)?;
        current_ancestry(&mut live)?;
        exact_child(&agent, &md_name, &md)?;
        let mut log = open_beneath(agent.as_fd(), &log_name, OpenMode::read_only()).map_err(io_error)?;
        let sidecar = bounded_read(&mut log, limit, &mut live)?;
        let input = project_admitted_day(&self.selection.selector(), &markdown, &sidecar)
            .map_err(DiaryCustodyError::Projection)?;
        // Hash exact raw streams on the host. Nothing from this digest or
        // the source identity is an input to the local neural consumer.
        let md_hash = ContentDigest::of(&markdown);
        let log_hash = ContentDigest::of(&sidecar);
        let identities = [identity(&self.root)?, identity(&diary)?, identity(&agent)?,
            identity(&md)?, identity(&log)?];
        let revision = ContentDigest::of_domain_stream("harw.dream.diary-source/v1", |writer|
            serde_json::to_writer(writer, &(
                self.selection.binding, self.selection.project.as_str(), self.selection.agent.as_str(),
                self.selection.date.as_str(), self.selection.reader.as_str(),
                self.selection.max_rows, self.selection.max_bytes_per_file,
                identities,
                md_hash, log_hash,
            )))
            .map_err(|_| DiaryCustodyError::Unavailable)?;
        current_ancestry(&mut live)?;
        exact_child(&agent, &md_name, &md)?;
        exact_child(&agent, &log_name, &log)?;
        if bounded_read(&mut md, limit, &mut live)? != markdown
            || bounded_read(&mut log, limit, &mut live)? != sidecar {
            return Err(DiaryCustodyError::Changed);
        }
        private_file(&md)?;
        private_file(&log)?;
        exact_child(&agent, &md_name, &md)?;
        exact_child(&agent, &log_name, &log)?;
        current_ancestry(&mut live)?;
        guard(&mut live)?;
        Ok(DiarySourceSnapshot { revision, input })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::{PermissionsExt, symlink}};
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_knowledge::{KnowledgeOrigin, KnowledgeStore, VisibilityScope};
    use harw_knowledge::diary::{DiaryEntry, DiaryTrigger, append};

    #[test]
    fn exact_private_writer_pair_and_revocation() -> TestResult {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_err(ctx("clock"))?.as_nanos();
        let parent = std::env::temp_dir().canonicalize()?
            .join(format!("harw-diary-custody-{}-{nonce}", std::process::id()));
        fs::create_dir(&parent)?;
        let root = parent.join("knowledge");
        fs::create_dir(&root)?;
        let project = OriginProjectId::parse(&"a".repeat(32))
            .ok_or(TestError::Missing("project"))?;
        let agent = AgentId::new("source-agent");
        let reader = AgentRoleRef::new("local-review");
        let date = "2026-12-29";
        let store = KnowledgeStore::new(&root).with_write_origin(KnowledgeOrigin::Project(project.clone()));
        append(&store, &DiaryEntry {
            agent_id: agent.clone(),
            recorded_at: "2026-12-29T00:00:00Z".parse().map_err(ctx("timestamp"))?,
            trigger: DiaryTrigger::EndOfSession,
            visibility: VisibilityScope::ExplicitlyGranted(vec![reader.clone()]),
            body: "synthetic fixture only".into(),
        }).map_err(ctx("append"))?;
        let selection = || DiarySourceSelection {
            binding: ContentDigest::of(b"synthetic-original-job"),
            agent: agent.clone(), date: date.into(), project: project.clone(), reader: reader.clone(),
            max_rows: 8, max_bytes_per_file: 64*1024,
        };
        let md = store.diary_path(&agent, date);
        let log = store.diary_log_path(&agent, date);
        fs::set_permissions(&md, fs::Permissions::from_mode(0o644))?;
        fs::set_permissions(&log, fs::Permissions::from_mode(0o600))?;
        let custody = LocalDiaryCustody::pin(&root, selection(), || true)
            .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
        assert!(matches!(custody.read(|| true), Err(DiaryCustodyError::Denied)));
        fs::set_permissions(&md, fs::Permissions::from_mode(0o600))?;
        let first = custody.read(|| true).map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
        assert_eq!(first.input.rows(), 1);
        assert!(custody.read(|| true).is_ok_and(|second| second.revision == first.revision));
        assert!(matches!(custody.read(|| false), Err(DiaryCustodyError::Denied)));
        let mut guards = 0;
        assert!(matches!(custody.read(|| { guards += 1; guards < 7 }), Err(DiaryCustodyError::Denied)));

        // Hard links, symlinks, and replaced roots must not enter this source.
        let other_path = parent.join("linked-sidecar");
        fs::hard_link(&log, &other_path)?;
        assert!(matches!(custody.read(|| true), Err(DiaryCustodyError::Denied)));
        fs::remove_file(&other_path)?;
        let original = parent.join("original-sidecar");
        fs::rename(&log, &original)?;
        symlink(&original, &log)?;
        assert!(custody.read(|| true).is_err());
        fs::remove_file(&log)?;
        fs::rename(&original, &log)?;
        assert!(custody.read(|| true).is_ok_and(|fresh| fresh.revision == first.revision));
        let renamed = parent.join("renamed-knowledge");
        fs::rename(&root, &renamed)?;
        fs::create_dir(&root)?;
        assert!(matches!(custody.read(|| true), Err(DiaryCustodyError::Changed)));
        let alias = parent.join("alias");
        symlink(&renamed, &alias)?;
        assert!(LocalDiaryCustody::pin(&alias, selection(), || true).is_err());
        fs::remove_dir_all(parent)?;
        Ok(())
    }
}
