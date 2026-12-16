//! Profile and personal journal boundaries before mount and after admission.

use std::os::unix::fs::{DirBuilderExt as _, symlink};

use super::*;
use crate::driver::{
    ArchiveJournalBinding, CancelSignal, DriverFuture, EventSink, Setting, TurnInput, TurnOutcome,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct JournalDriver(Option<ArchiveJournalBinding>);

impl TurnDriver for JournalDriver {
    fn archive_journal_binding(&self, _: &SessionId) -> Result<ArchiveJournalBinding, HostError> {
        self.0
            .clone()
            .ok_or(HostError::NotImplemented("archive journal binding"))
    }

    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        unreachable!("checking journal separation must never create a session")
    }

    fn run_turn(
        &self,
        _: TurnInput,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        unreachable!("checking journal separation must never run a turn")
    }

    fn resume_after_approval(
        &self,
        _: &SessionId,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        unreachable!("checking journal separation must never resume a turn")
    }

    fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
        unreachable!("checking journal separation must never change settings")
    }

    fn model_name(&self, _: &SessionId) -> Option<String> {
        None
    }
}

fn directory(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

struct Fixture {
    _temp: tempfile::TempDir,
    sessions: PathBuf,
    remote: PathBuf,
    host: PathBuf,
    personal: TranscriptStore,
    id: SessionId,
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let sessions = root.join("sessions");
        let remote = root.join("remote");
        let host = remote.join("host");
        let personal = TranscriptStore::new(&remote.join("personal-uia/transcripts"));
        directory(&sessions)?;
        directory(&remote.join("sessions"))?;
        directory(RecordStore::new(&host).root())?;
        directory(personal.root())?;
        Ok(Self {
            _temp: temp,
            sessions,
            remote,
            host,
            personal,
            id: SessionId::new(),
        })
    }

    fn pin(&self) -> Result<Arc<ProfileJournals>, HostError> {
        ProfileJournals::pin(&self.sessions, &self.host, &self.sessions).map(Arc::new)
    }

    fn binding(&self) -> ArchiveJournalBinding {
        ArchiveJournalBinding {
            root: self.sessions.clone(),
            thread: ThreadRef::from_str(format!("cli-session:{}", self.id.as_str())),
        }
    }

    fn separate(&self) -> Result<SeparateJournal, HostError> {
        self.pin()?.separate(
            &JournalDriver(Some(self.binding())),
            &self.id,
            &self.personal,
        )
    }
}

#[test]
fn isolated_journal_accepts_new_and_existing_files_beside_an_unrelated_profile_chat() -> TestResult
{
    let fx = Fixture::new()?;
    let ordinary = TranscriptStore::new(&fx.sessions).transcript_path(&SessionId::new())?;
    fs::write(&ordinary, b"profile")?;
    let journal = fx.separate()?;
    let personal = fx.personal.transcript_path(&fx.id)?;
    assert!(!personal.try_exists()?);
    fs::write(&personal, b"private")?;
    fs::write(lease::lease_path(fx.personal.root(), &fx.id)?, b"")?;
    journal.confirm()?;
    fx.separate()?.confirm()?;
    assert_eq!(fs::read(ordinary)?, b"profile");
    assert_eq!(fs::read(personal)?, b"private");
    Ok(())
}

#[test]
fn different_index_overlapping_roots_and_directory_aliases_are_refused() -> TestResult {
    let fx = Fixture::new()?;
    let root = fx.sessions.parent().ok_or("missing fixture parent")?;
    let other = root.join("another-profile");
    directory(&other)?;
    assert!(matches!(
        ProfileJournals::pin(&fx.sessions, &fx.host, &other),
        Err(HostError::Revoked)
    ));
    let alias = root.join("sessions-alias");
    symlink(&fx.sessions, &alias)?;
    for invalid in [root, &fx.remote, &fx.host, fx.personal.root(), &alias] {
        assert!(matches!(
            ProfileJournals::pin(invalid, &fx.host, invalid),
            Err(HostError::Revoked)
        ));
    }
    let misplaced = fx.remote.join("personal-uia-copy/transcripts");
    directory(&misplaced)?;
    let unexpected = fx.remote.join("personal-uia/another-store");
    directory(&unexpected)?;
    let linked = fx.remote.join("personal-uia/alias/transcripts");
    directory(&fx.remote.join("personal-uia/alias"))?;
    symlink(&fx.sessions, &linked)?;
    let pinned = fx.pin()?;
    let driver = JournalDriver(Some(fx.binding()));
    for path in [&fx.sessions, &misplaced, &unexpected, &linked] {
        assert!(matches!(
            pinned.separate(&driver, &fx.id, &TranscriptStore::new(path)),
            Err(HostError::Revoked)
        ));
    }
    Ok(())
}

#[test]
fn driver_must_bind_the_exact_profile_and_cli_thread() -> TestResult {
    let fx = Fixture::new()?;
    let pinned = fx.pin()?;
    let check = |binding| pinned.separate(&JournalDriver(binding), &fx.id, &fx.personal);
    assert!(matches!(check(None), Err(HostError::NotImplemented(_))));
    let mut wrong_root = fx.binding();
    wrong_root.root = fx.remote.join("sessions");
    let mut wrong_thread = fx.binding();
    wrong_thread.thread = ThreadRef::from_str("cli-session:another-chat");
    let mut wrong_origin = fx.binding();
    wrong_origin.thread = ThreadRef::from_str(format!("hosted:{}", fx.id.as_str()));
    for binding in [wrong_root, wrong_thread, wrong_origin] {
        assert!(matches!(check(Some(binding)), Err(HostError::Revoked)));
    }
    check(Some(fx.binding()))?.confirm()?;
    Ok(())
}

#[test]
fn replacing_a_pinned_directory_revokes_an_existing_journal() -> TestResult {
    for name in ["sessions", "remote", "remote/host"] {
        let fx = Fixture::new()?;
        let journal = fx.separate()?;
        let root = fx.sessions.parent().ok_or("missing fixture parent")?;
        let current = root.join(name);
        let replaced = root.join("replaced");
        fs::rename(&current, &replaced)?;
        directory(&current)?;
        // Restore the original children so only the selected directory changed.
        let children = fs::read_dir(&replaced)?.collect::<io::Result<Vec<_>>>()?;
        for entry in children {
            fs::rename(entry.path(), current.join(entry.file_name()))?;
        }
        assert!(
            matches!(journal.confirm(), Err(HostError::Revoked)),
            "{name}"
        );
        fx.separate()?.confirm()?;
    }
    Ok(())
}

#[test]
fn ordinary_or_hosted_id_collisions_block_mount_and_later_use() -> TestResult {
    let fx = Fixture::new()?;
    let journal = fx.separate()?;
    let hosted = RecordStore::new(&fx.host);
    let mut occupied = vec![hosted.root().join(format!("{}.json", fx.id.as_str()))];
    for root in [&fx.sessions, &fx.remote.join("sessions")] {
        occupied.push(TranscriptStore::new(root).transcript_path(&fx.id)?);
        occupied.push(meta::meta_path(root, &fx.id));
        occupied.push(lease::lease_path(root, &fx.id)?);
    }
    for path in occupied {
        fs::write(&path, b"partial")?;
        assert!(
            matches!(journal.confirm(), Err(HostError::Revoked)),
            "{path:?}"
        );
        assert!(matches!(fx.separate(), Err(HostError::Revoked)), "{path:?}");
        assert_eq!(fs::read(&path)?, b"partial");
        fs::remove_file(path)?;
        journal.confirm()?;
    }
    Ok(())
}

#[test]
fn linked_transcripts_and_leases_are_rejected_before_and_after_mount() -> TestResult {
    let fx = Fixture::new()?;
    let journal = fx.separate()?;
    let other = TranscriptStore::new(&fx.sessions).transcript_path(&SessionId::new())?;
    fs::write(&other, b"ordinary chat")?;
    for path in [
        fx.personal.transcript_path(&fx.id)?,
        lease::lease_path(fx.personal.root(), &fx.id)?,
    ] {
        fs::hard_link(&other, &path)?;
        assert!(matches!(journal.confirm(), Err(HostError::Revoked)));
        assert!(matches!(fx.separate(), Err(HostError::Revoked)));
        fs::remove_file(&path)?;
        symlink(&other, &path)?;
        assert!(matches!(journal.confirm(), Err(HostError::Revoked)));
        assert!(matches!(fx.separate(), Err(HostError::Revoked)));
        fs::remove_file(path)?;
        journal.confirm()?;
    }
    assert_eq!(fs::read(other)?, b"ordinary chat");
    Ok(())
}
