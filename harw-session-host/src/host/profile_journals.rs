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
use harw_session_store::{SessionStoreError, TranscriptStore, lease, meta, session_part};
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
        let root = self.personal.parent().ok_or(HostError::Revoked)?;
        if !root.starts_with(profile.remote.path.join("personal-uia"))
            || !root.ends_with("transcripts")
            || Directory::open(root)?.identity()? == profile.sessions.identity()?
        {
            return Err(HostError::Revoked);
        }
        let id = &self.session;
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
