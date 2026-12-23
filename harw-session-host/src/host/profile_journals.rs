//! A profile journal can coexist with personal transcripts only when the host
//! owns the concrete stores and can establish their separation before repair.

use std::{
    fs::{self, File},
    io,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_fsutil::{ensure_owned_directory, open_dir_nofollow};
use harw_session_store::{
    PartId, SessionStoreError, TranscriptStore, lease, meta, part_sessions_root, session_part,
};
use harw_types::{SessionId, ThreadRef};

use super::{HostConfig, HostError, ProfileShare, RecordStore, SessionHost, ToolHost, TurnDriver};
use crate::{DurableApprovals, DurableTranscripts};

impl SessionHost {
    /// Recover this gateway's hosted records and open its durable journals.
    /// A shared index, replay, approvals and recovery must refer to the same
    /// profile store. Generic caller-supplied backends provide no such proof.
    ///
    /// # Errors
    /// Rejects overlapping stores before repairing a tail or changing the
    /// owner epoch. Does not enumerate or repair unrelated profile sessions.
    /// A hosted session whose project route cannot be verified is left alone:
    /// it stays unusable, but does not keep the others from starting.
    pub fn open_with_journals(
        config: HostConfig,
        driver: Arc<dyn TurnDriver>,
        sessions_root: &Path,
        tools: ToolHost,
        profile: Option<ProfileShare>,
    ) -> Result<Self, HostError> {
        let binding = profile
            .as_ref()
            .map(|share| {
                ProfileJournals::pin(
                    sessions_root,
                    &config.state_dir,
                    share.index.sessions_root(),
                )
                .map(Arc::new)
            })
            .transpose()?;
        let transcripts = DurableTranscripts::open(sessions_root)?;
        let approvals = DurableApprovals::open(sessions_root)?;
        let mut sessions = Vec::new();
        let mut skipped = 0_usize;
        for record in RecordStore::new(&config.state_dir).list()? {
            if route_is_verifiable(sessions_root, &record.session_id)? {
                sessions.push(record.session_id);
            } else {
                skipped += 1;
            }
        }
        if skipped > 0 {
            tracing::warn!(
                skipped,
                "session host: hosted sessions without a verifiable project route"
            );
        }
        if let Some(binding) = &binding {
            binding.confirm()?;
            for session in &sessions {
                single_file_if_present(
                    &TranscriptStore::new(sessions_root).transcript_path(session)?,
                )?;
            }
        }
        transcripts.repair_tails(&sessions)?;
        Self::open_inner(
            config,
            driver,
            Arc::new(transcripts),
            Arc::new(approvals),
            tools,
            profile,
            binding,
        )
    }
}

/// `false` = the session's project route is damaged. Other failures stay errors.
fn route_is_verifiable(sessions_root: &Path, session: &SessionId) -> Result<bool, HostError> {
    match session_part(sessions_root, session) {
        Ok(_) => Ok(true),
        Err(SessionStoreError::Io(error)) if error.kind() == io::ErrorKind::InvalidData => {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

struct Directory {
    path: PathBuf,
    file: File,
}

impl Directory {
    fn open(path: &Path) -> Result<Self, HostError> {
        if !path.is_absolute() || fs::canonicalize(path)? != path {
            return Err(HostError::Revoked);
        }
        let file = File::from(open_dir_nofollow(path)?);
        ensure_owned_directory(&file)?;
        Ok(Self {
            path: path.into(),
            file,
        })
    }

    fn identity(&self) -> Result<(u64, u64), HostError> {
        let info = self.file.metadata()?;
        Ok((info.dev(), info.ino()))
    }

    fn confirm(&self) -> Result<(), HostError> {
        if Self::open(&self.path)?.identity()? != self.identity()? {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}

pub(super) struct ProfileJournals {
    sessions: Directory,
    remote: Directory,
    host: Directory,
}

impl ProfileJournals {
    fn pin(sessions: &Path, host: &Path, index: &Path) -> Result<Self, HostError> {
        let remote = host.parent().ok_or(HostError::Revoked)?;
        if sessions != index || sessions.starts_with(remote) || remote.starts_with(sessions) {
            return Err(HostError::Revoked);
        }
        let journals = Self {
            sessions: Directory::open(sessions)?,
            remote: Directory::open(remote)?,
            host: Directory::open(host)?,
        };
        let ordinary = journals.sessions.identity()?;
        if ordinary == journals.remote.identity()? || ordinary == journals.host.identity()? {
            return Err(HostError::Revoked);
        }
        Ok(journals)
    }

    fn confirm(&self) -> Result<(), HostError> {
        self.sessions.confirm()?;
        self.remote.confirm()?;
        self.host.confirm()
    }

    pub(super) fn separate(
        self: &Arc<Self>,
        driver: &dyn TurnDriver,
        session: &SessionId,
        transcript: &TranscriptStore,
    ) -> Result<SeparateJournal, HostError> {
        let binding = driver.archive_journal_binding(session)?;
        if binding.root != self.sessions.path
            || binding.thread != ThreadRef::from_str(format!("cli-session:{}", session.as_str()))
        {
            return Err(HostError::Revoked);
        }
        let journal = SeparateJournal {
            profile: Arc::clone(self),
            session: session.clone(),
            personal: transcript.transcript_path(session)?,
        };
        journal.confirm()?;
        Ok(journal)
    }
}

/// A personal transcript never doubles as a profile, hosted or old private
/// session. Recheck at reads, writes and each ordered transport release.
pub(super) struct SeparateJournal {
    profile: Arc<ProfileJournals>,
    session: SessionId,
    personal: PathBuf,
}

impl SeparateJournal {
    pub(super) fn confirm(&self) -> Result<(), HostError> {
        let profile = &self.profile;
        profile.confirm()?;
        let folder = self.personal.parent().ok_or(HostError::Revoked)?;
        let (root, part) = transcripts_root(folder).ok_or(HostError::Revoked)?;
        if !root.starts_with(profile.remote.path.join("personal-uia"))
            || !root.ends_with("transcripts")
            || Directory::open(root)?.identity()? == profile.sessions.identity()?
        {
            return Err(HostError::Revoked);
        }
        let id = &self.session;
        if let Some(part) = &part {
            if part_sessions_root(root, part)?.as_deref() != Some(folder) {
                return Err(HostError::Revoked);
            }
            Directory::open(folder)?;
        }
        // A part needs exactly this route, every other conversation needs none.
        if session_part(root, id)? != part {
            return Err(HostError::Revoked);
        }
        let hosted = RecordStore::new(&profile.host.path);
        absent(&hosted.root().join(format!("{}.json", id.as_str())))?;
        for ordinary in [
            &profile.sessions.path,
            &profile.remote.path.join("sessions"),
        ] {
            // A session of an isolated project is a profile session too.
            if !matches!(session_part(ordinary, id), Ok(None)) {
                return Err(HostError::Revoked);
            }
            absent(&TranscriptStore::new(ordinary).transcript_path(id)?)?;
            absent(&meta::meta_path(ordinary, id))?;
            absent(&lease::lease_path(ordinary, id)?)?;
        }
        single_file_if_present(&self.personal)?;
        single_file_if_present(&lease::lease_path(root, id)?)
    }
}

/// The transcripts folder of a personal session and, in an isolated project,
/// its part.
fn transcripts_root(folder: &Path) -> Option<(&Path, Option<PartId>)> {
    let name = folder.file_name()?.to_str();
    match name.and_then(|name| PartId::parse(name).ok()) {
        Some(part) => Some((folder.parent()?.parent()?, Some(part))),
        None => Some((folder, None)),
    }
}

fn absent(path: &Path) -> Result<(), HostError> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
        Ok(_) => Err(HostError::Revoked),
    }
}

fn single_file_if_present(path: &Path) -> Result<(), HostError> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
        Ok(info) if info.is_file() && info.nlink() == 1 => Ok(()),
        Ok(_) => Err(HostError::Revoked),
    }
}

#[cfg(test)]
mod tests;

/// Journals of conversations in isolated projects.
#[cfg(test)]
mod part_tests {
    use std::os::unix::fs::{DirBuilderExt as _, symlink};

    use harw_session_store::bind_session;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    fn directory(path: &Path) -> io::Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        profile: Arc<ProfileJournals>,
        sessions: PathBuf,
        transcripts: PathBuf,
        part: PartId,
        id: SessionId,
    }

    impl Fixture {
        /// The session is not bound yet.
        fn new() -> TestResult<Self> {
            let temp = tempfile::tempdir()?;
            let root = temp.path().canonicalize()?;
            let sessions = root.join("sessions");
            let host = root.join("remote/host");
            let transcripts = root.join("remote/personal-uia/instances/one/transcripts");
            directory(&sessions)?;
            directory(&root.join("remote/sessions"))?;
            directory(RecordStore::new(&host).root())?;
            directory(&transcripts)?;
            Ok(Self {
                _temp: temp,
                profile: ProfileJournals::pin(&sessions, &host, &sessions).map(Arc::new)?,
                sessions,
                transcripts,
                part: PartId::parse(&"a1".repeat(32))?,
                id: SessionId::new(),
            })
        }

        fn bound() -> TestResult<Self> {
            let fx = Self::new()?;
            bind_session(&fx.transcripts, &fx.id, &fx.part)?;
            Ok(fx)
        }

        fn folder(&self, part: &PartId) -> TestResult<PathBuf> {
            Ok(part_sessions_root(&self.transcripts, part)?.ok_or("missing part")?)
        }

        /// The journal of this session with its transcript in `folder`.
        fn journal(&self, folder: &Path) -> SeparateJournal {
            SeparateJournal {
                profile: Arc::clone(&self.profile),
                session: self.id.clone(),
                personal: folder.join(format!("{}.jsonl", self.id.as_str())),
            }
        }

        fn revoked(&self, folder: &Path) -> bool {
            matches!(self.journal(folder).confirm(), Err(HostError::Revoked))
        }
    }

    #[test]
    fn a_bound_session_is_accepted_only_in_its_own_part() -> TestResult {
        let fx = Fixture::bound()?;
        let folder = fx.folder(&fx.part)?;
        let journal = fx.journal(&folder);
        let stored = TranscriptStore::new(&fx.transcripts).transcript_path(&fx.id)?;
        assert_eq!(journal.personal, stored);
        journal.confirm()?;
        fs::write(&stored, b"private")?;
        fs::write(lease::lease_path(&fx.transcripts, &fx.id)?, b"")?;
        journal.confirm()?;
        assert_eq!(fs::read(stored)?, b"private");

        let other = PartId::parse(&"b2".repeat(32))?;
        bind_session(&fx.transcripts, &SessionId::new(), &other)?;
        assert!(fx.revoked(&fx.folder(&other)?));
        assert!(fx.revoked(&fx.transcripts));
        Ok(())
    }

    #[test]
    fn a_part_needs_a_route_of_this_session() -> TestResult {
        let fx = Fixture::new()?;
        bind_session(&fx.transcripts, &SessionId::new(), &fx.part)?;
        assert!(fx.revoked(&fx.folder(&fx.part)?));
        // Without a route the session is an ordinary one, beside the parts.
        fx.journal(&fx.transcripts).confirm()?;
        Ok(())
    }

    #[test]
    fn only_the_exact_part_folder_counts() -> TestResult {
        let fx = Fixture::bound()?;
        let folder = fx.folder(&fx.part)?;
        let isolated = folder.parent().ok_or("missing parent")?;
        let elsewhere = fx.transcripts.join("other").join(fx.part.as_str());
        let below = folder.join("below");
        let nested = folder.join(fx.part.as_str());
        for path in [&elsewhere, &below, &nested] {
            directory(path)?;
        }
        for path in [&elsewhere, &below, &nested, &isolated.join("routes")] {
            assert!(fx.revoked(path), "{path:?}");
        }
        fx.journal(&folder).confirm()?;
        Ok(())
    }

    #[test]
    fn a_replaced_part_or_a_lost_route_is_an_error() -> TestResult {
        let fx = Fixture::bound()?;
        let folder = fx.folder(&fx.part)?;
        let journal = fx.journal(&folder);
        let moved = fx.transcripts.join("moved");
        fs::rename(&folder, &moved)?;
        symlink(&moved, &folder)?;
        assert!(journal.confirm().is_err());
        fs::remove_file(&folder)?;
        fs::rename(&moved, &folder)?;
        journal.confirm()?;

        fs::write(&journal.personal, b"private")?;
        let routes = folder.parent().ok_or("missing parent")?.join("routes");
        fs::remove_file(routes.join(format!("{}.route.json", fx.id.as_str())))?;
        assert!(journal.confirm().is_err());
        Ok(())
    }

    #[test]
    fn links_and_profile_collisions_are_refused_in_a_part() -> TestResult {
        let fx = Fixture::bound()?;
        let journal = fx.journal(&fx.folder(&fx.part)?);
        let profile = TranscriptStore::new(&fx.sessions);
        let other = profile.transcript_path(&SessionId::new())?;
        fs::write(&other, b"ordinary chat")?;
        fs::hard_link(&other, &journal.personal)?;
        assert!(matches!(journal.confirm(), Err(HostError::Revoked)));
        fs::remove_file(&journal.personal)?;
        journal.confirm()?;

        let same = profile.transcript_path(&fx.id)?;
        fs::write(&same, b"ordinary chat")?;
        assert!(matches!(journal.confirm(), Err(HostError::Revoked)));
        fs::remove_file(same)?;
        journal.confirm()?;
        Ok(())
    }
}
