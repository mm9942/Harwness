//! The assistant of this phone works on the owner's hosts.
//!
//! In standalone mode this module mounts the `hosts.*` tools of `harw-tool-hosts` on every
//! hosted session. The on-device core knows no host itself: identity, Tor and pins belong to
//! the core of the cloud connection. The platform passes the hosts in as [`HostSources`]
//! through `MobileCore::set_host_sources`.
//!
//! # Security contract
//! - One switch of the owner decides: off (the default), read, read and change. It is read again
//!   in every call, so lowering it acts at once, also in open chats. Nothing here can raise it.
//! - The right that each host gave this phone is still needed. Nothing here gives, asks for or
//!   widens a right.
//! - A host whose identity could not be verified is never dialled, and there is no other way
//!   than the protected route of the platform.
//! - An effect is sent once. The receipt of a command is stored before the first byte is sent;
//!   without it nothing is sent. A lost answer is reported as unknown and never as failed.
//! - A free shell line needs a person in the platform's own window, in every approval mode.
//! - Only transfers that the assistant started are shown to it. Attachments come only from the
//!   chat that calls the tool.
//! - Names, paths, lines and contents are never logged and never part of `Debug`.

use std::path::Path;
use std::sync::Arc;

use crate::{
    MobileCopy, MobileDownload, MobileError, MobileFileSource, MobileTextPreview, MobileTransfer,
    MobileUpload, home::AppHome,
};

/// What the assistant may do on the owner's hosts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, uniffi::Enum)]
pub enum MobileHostToolsMode {
    #[default]
    Off,
    Read,
    ReadAndChange,
}

/// The stored choice of the owner. Off at first, and off whenever it cannot be read.
#[uniffi::export]
pub fn host_tools_mode(files_dir: String) -> Result<MobileHostToolsMode, MobileError> {
    Ok(AppHome::open(Path::new(&files_dir))?.host_tools_mode())
}

/// Stores the choice. A lower one acts at once; tools that change something appear only in
/// chats that are opened afterwards.
#[uniffi::export]
pub fn set_host_tools_mode(
    files_dir: String,
    mode: MobileHostToolsMode,
) -> Result<(), MobileError> {
    AppHome::open(Path::new(&files_dir))?.set_host_tools_mode(mode)
}

/// One host that the owner enrolled on this phone.
#[derive(Clone, uniffi::Record)]
pub struct MobileAssistantHost {
    pub node_id: String,
    pub name: String,
    /// Its identity could not be verified. It is never dialled.
    pub unverified: bool,
}

/// Why the platform has no answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum HostSourceError {
    #[error("this host is not known")]
    HostUnknown,
    #[error("the identity of this host could not be verified")]
    Unverified,
    #[error("the hosts are not known yet")]
    HostsMissing,
    #[error("the keys are locked")]
    Locked,
    #[error("no space left")]
    NoSpace,
    #[error("too many transfers")]
    TooMany,
    #[error("the place is gone")]
    PlaceGone,
    #[error("the hosts are not available now")]
    Unavailable,
    /// The transfer may have been stored.
    #[error("no answer; it may have been stored")]
    Unanswered,
}

impl From<uniffi::UnexpectedUniFFICallbackError> for HostSourceError {
    fn from(_: uniffi::UnexpectedUniFFICallbackError) -> Self {
        // The payload is deliberately ignored: it must never be formatted.
        Self::Unanswered
    }
}

/// A free shell line that a person must see completely before it runs.
#[derive(Clone, uniffi::Record)]
pub struct MobileHostLine {
    /// Names this question in [`HostSources::withdraw_line`].
    pub id: String,
    pub host_id: String,
    pub host_name: String,
    pub account: String,
    pub profile: String,
    pub folder: String,
    pub line: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileHostLineAnswer {
    Confirmed,
    Declined,
    /// Nobody could answer.
    NoPerson,
}

/// The owner's hosts as the platform holds them. Every call blocks and comes from a worker
/// thread.
#[uniffi::export(with_foreign)]
pub trait HostSources: Send + Sync {
    /// The complete set. Empty means that no host is enrolled.
    fn hosts(&self) -> Result<Vec<MobileAssistantHost>, HostSourceError>;
    /// A new source with the keys for searching and changing. The caller ends it.
    fn source(&self, node_id: String) -> Result<Arc<MobileFileSource>, HostSourceError>;
    /// The three below store a transfer and return its ID.
    fn download(&self, download: MobileDownload) -> Result<String, HostSourceError>;
    fn upload(&self, upload: MobileUpload) -> Result<String, HostSourceError>;
    fn copy(&self, copy: MobileCopy) -> Result<String, HostSourceError>;
    /// `None` means that the transfers are not known now.
    fn transfers(&self) -> Result<Option<Vec<MobileTransfer>>, HostSourceError>;
    /// Shows the complete line to a person and waits for the answer.
    fn confirm_line(&self, line: MobileHostLine) -> Result<MobileHostLineAnswer, HostSourceError>;
    /// Closes the question. Must not fail.
    fn withdraw_line(&self, id: String);
}

/// What an approved call does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileHostAction {
    EditFile,
    CreateFile,
    CreateFolder,
    Rename,
    Move,
    /// To the trash; it can be restored.
    Delete,
    Restore,
    /// Deletes for good.
    Purge,
    Copy,
    Run,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileHostPlaceKind {
    /// Host names need not be unique, so the ID is given too. `export` is a label.
    Host {
        name: String,
        id: String,
        export: String,
    },
    /// The assistant's own workspace.
    Workspace,
    /// A file attached to the chat; the path is its name.
    Attachment,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileHostPlace {
    pub kind: MobileHostPlaceKind,
    pub path: String,
}

/// What the approval window shows. Hidden characters are visible already, except in `changes`.
#[derive(uniffi::Record)]
pub struct MobileHostQuestion {
    pub action: MobileHostAction,
    pub host: Option<String>,
    pub host_id: Option<String>,
    pub path: Option<MobileHostPlace>,
    /// Where something is renamed, moved or copied to.
    pub target: Option<MobileHostPlace>,
    /// A copy overwrites what is at `target`.
    pub replaces: bool,
    /// A purge also deletes entries that this phone cannot see.
    pub include_hidden: bool,
    pub changes: Option<MobileTextPreview>,
    pub account: Option<String>,
    pub profile: Option<String>,
    pub folder: Option<String>,
    /// The argv as a JSON list, or the shell line.
    pub command: Option<String>,
    /// Nothing can be restored afterwards.
    pub permanent: bool,
}

#[derive(uniffi::Enum)]
pub enum MobileHostReview {
    Ready {
        question: MobileHostQuestion,
    },
    /// The call would fail now, for example because the file has changed.
    Refused {
        detail: String,
    },
}

#[cfg(not(all(unix, feature = "local-host")))]
pub(crate) use absent::{HostToolsHub, with_workspace};
#[cfg(all(unix, feature = "local-host"))]
pub(crate) use tools::{ChatFiles, HostToolsContributor, HostToolsHub, notice, review};
#[cfg(all(unix, feature = "local-host"))]
pub(crate) use workspace::with_workspace;

/// Builds without the on-device host have no assistant that could use the hosts.
#[cfg(not(all(unix, feature = "local-host")))]
mod absent {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::HostSources;
    use crate::TransferFiles;

    #[derive(Default)]
    pub(crate) struct HostToolsHub;

    impl HostToolsHub {
        #[allow(clippy::unused_self)]
        pub(crate) fn set(&self, sources: Option<Arc<dyn HostSources>>, directory: PathBuf) {
            drop((sources, directory));
        }
    }

    pub(crate) fn with_workspace(files: Arc<dyn TransferFiles>) -> Arc<dyn TransferFiles> {
        files
    }
}

#[cfg(all(unix, feature = "local-host"))]
mod tools {
    use std::collections::{HashMap, HashSet};
    use std::future::Future;
    use std::io;
    use std::os::fd::{AsFd, OwnedFd};
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use harw_fsutil::{
        EntryType, OpenMode, WalkLimits, open_beneath, open_dir_nofollow, walk_beneath_fd,
    };
    use harw_local_host::ext::{
        AssemblyContributor, AssemblyInputs, AssemblyParts, RuntimeResult, ToolCall,
        ToolExecutionContext, ToolName, serde_json,
    };
    use harw_protocol::cloud_files::EntryKind;
    use harw_protocol::cloud_files_v2::{
        Change, ChangeResult, FileOrigin, FileRow, HostExport, HostRefusal, RunCommand, RunMode,
        RunProfile, valid_path,
    };
    use harw_protocol::operator_command::{CommandSpec, ExpressionProfile, Receipt};
    use harw_sealed_files::change::TextPreview;
    use harw_sealed_files::client::{HostClient, HostError, RunOutput, SearchResult, TextPiece};
    use harw_sealed_files::store::{
        CommandRecord, StoreError, StoredCommand, TransferStore, WrapError,
    };
    use harw_sealed_files::transfer::{
        FailReason, LocalError, TargetRule, TransferKind, TransferState, TransferView,
    };
    use harw_tool_hosts::{
        Confirmation, CopyFrom, CopyOrder, CopyTo, HostAction, HostCommand, HostEntry, HostFail,
        HostFiles, HostFuture, HostJob, HostQuery, HostQuestion, HostToolProvider, LocalPlace,
        PlaceKind, QuestionPlace, RunOrder, ShellProposal, is_protected,
    };
    use harw_types::{NodeId, SessionId, ToolCallId};
    use serde::{Deserialize, Serialize};
    use tokio::time::timeout_at;
    use tokio_util::sync::CancellationToken;

    use super::workspace::Place;
    use super::{
        HostSourceError, HostSources, MobileAssistantHost, MobileHostAction, MobileHostLine,
        MobileHostLineAnswer, MobileHostPlace, MobileHostPlaceKind, MobileHostQuestion,
        MobileHostReview, MobileHostToolsMode,
    };
    use crate::home::{AppHome, create_private_dir, write_private_atomic};
    use crate::{
        MobileCopy, MobileCopyFile, MobileDownload, MobileDownloadFile, MobileFilePath,
        MobileFileSource, MobileTargetRule, MobileTextPreview, MobileTransfer,
        MobileTransferFailure, MobileTransferKind, MobileTransferState, MobileUpload,
        MobileUploadFile,
    };

    /// The list is read again after this time; the platform also reports every change.
    const LIST_AGE: Duration = Duration::from_secs(60);
    /// How long exports and profiles of a host count as known.
    const FACTS_AGE: Duration = Duration::from_secs(30);
    /// Limit for asking all hosts together. A slower host answers the next call.
    const HOSTS_WAIT: Duration = Duration::from_secs(25);
    const MAX_JOBS_SHOWN: usize = 20;
    const MAX_STARTED: usize = 100;
    const MAX_FOLDER_DEPTH: usize = 64;
    const MAX_FOLDER_ENTRIES: usize = 10_000;
    /// When the store of commands is full, the newest ones and those of the last 30 days stay.
    const KEPT_COMMANDS: usize = 500;
    const COMMAND_KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);
    const STORE_TRIES: u32 = 10;
    const STORE_PAUSE: Duration = Duration::from_millis(200);
    /// An attachment that was copied out but never became a transfer.
    const STAGING_KEEP: Duration = Duration::from_secs(24 * 60 * 60);
    /// A stored transfer may be missing in the platform's list for a moment.
    const STAGING_SETTLE: Duration = Duration::from_secs(10 * 60);

    const COMMANDS_DIR: &str = "assistant-commands";
    const STAGING_DIR: &str = "assistant-files";
    const STARTED_FILE: &str = "assistant-transfers.json";
    const STAGED_DATA: &str = "data";
    const STAGED_TRANSFER: &str = "transfer";

    const NOTE: &str = "It uses the right that each host gave this phone; it cannot give rights.";
    const SWITCHED_OFF: &str = "Work on the owner's hosts is switched off. Only the owner can \
        switch it on in this app: Settings, \"Personal UIA on this device\", \"Assistant works on \
        my hosts\".";
    const READ_ONLY: &str = "Only reading on the owner's hosts is allowed. Nothing was changed. \
        Only the owner can allow changes in this app: Settings, \"Personal UIA on this device\", \
        \"Assistant works on my hosts\".";
    const NOT_AVAILABLE: &str = "The owner's hosts are not available now. Try again later.";
    const NO_HOST: &str = "No host is enrolled on this phone. The owner can add one in this app: \
        connect a server in the connection settings, or add a pinned device under Files.";
    const HOST_GONE: &str = "This host is no longer enrolled on this phone. Use hosts.list.";
    const ROUTE_OFF: &str = "The protected route (VPN) of this phone is off or not ready. Nothing \
        was sent. Only the owner can switch it on in this app.";
    const TOO_MANY: &str =
        "This phone holds too many transfers. Nothing was started. The owner must remove some.";
    const COMMANDS_LOST: &str = "The records of commands on this phone cannot be used now. No \
        command was started by this call.";
    const TOO_MANY_COMMANDS: &str = "This phone holds the records of too many commands. No \
        command was started by this call. Records older than 30 days make room by themselves; \
        those of a host leave when the owner removes that host from this phone.";
    const RECORD_UNREADABLE: &str = "The record of this command cannot be read now. It may have \
        run. Never start it again; ask for its state later.";
    const TRANSFERS_UNKNOWN: &str = "The state of the transfers is not known now. Do not start \
        them again; ask later.";
    const INCOMPLETE_FOLDER: &str = "The folder holds entries that this phone cannot see or name. \
        Nothing was started. Copy the wanted files or subfolders one by one.";
    const UNUSABLE_FOLDER: &str = "The folder in the workspace holds links, special files, names \
        that are not text, or too many entries. Nothing was started. Copy a smaller part.";
    const LONG_PATH: &str =
        "A path of the copy is too long or not valid for the target. Nothing was started.";
    const PROTECTED: &str = "The folder holds entries of git or harw, which may not be written \
        to the workspace. Nothing was started. Copy the other parts one by one.";
    const NO_ATTACHMENTS: &str = "Attachments cannot be read now. Nothing was started. The owner \
        attaches the file to this chat with the picker.";

    /// Only one change of [`STARTED_FILE`] at a time.
    static STARTED: Mutex<()> = Mutex::new(());

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn notice(text: &str) -> HostFail {
        HostFail::Notice(text.to_owned())
    }

    fn random_id() -> Result<String, HostFail> {
        let mut bytes = [0_u8; 16];
        aws_lc_rs::rand::fill(&mut bytes).map_err(|_| notice(NOT_AVAILABLE))?;
        Ok(hex::encode(bytes))
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
            .unwrap_or(0)
    }

    async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        tokio::task::spawn_blocking(work).await.ok()
    }

    fn source_fail(error: HostSourceError) -> HostFail {
        match error {
            HostSourceError::HostUnknown => notice(HOST_GONE),
            HostSourceError::Unverified => HostError::IdentityChanged.into(),
            HostSourceError::HostsMissing | HostSourceError::Unavailable => notice(NOT_AVAILABLE),
            HostSourceError::Locked => LocalError::Locked.into(),
            HostSourceError::NoSpace => LocalError::NoSpace.into(),
            HostSourceError::TooMany => notice(TOO_MANY),
            HostSourceError::PlaceGone => LocalError::Gone.into(),
            HostSourceError::Unanswered => HostError::Unanswered.into(),
        }
    }

    fn store_fail(error: StoreError) -> HostFail {
        match error {
            StoreError::Wrap(WrapError::Locked) => LocalError::Locked.into(),
            StoreError::NoSpace => LocalError::NoSpace.into(),
            StoreError::TooMany => notice(TOO_MANY_COMMANDS),
            StoreError::Io(_)
            | StoreError::Damaged
            | StoreError::Newer
            | StoreError::ReadOnly
            | StoreError::Exists
            | StoreError::Wrap(WrapError::Lost | WrapError::Failed) => notice(COMMANDS_LOST),
        }
    }

    fn local_fail(error: &io::Error) -> HostFail {
        match error.kind() {
            io::ErrorKind::NotFound => LocalError::Gone.into(),
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => LocalError::NoSpace.into(),
            _ => LocalError::Failed.into(),
        }
    }

    /// Files that a person attached to a chat of this device.
    pub(crate) trait ChatFiles: Send + Sync {
        /// Writes the file `name` of exactly this chat to the new file `to`.
        fn fetch(
            &self,
            session: SessionId,
            name: String,
            to: PathBuf,
        ) -> Pin<Box<dyn Future<Output = Result<(), HostFail>> + Send + '_>>;
    }

    // --- Hosts of the platform -------------------------------------------

    /// Where the tools find the hosts. It outlives the on-device host and every change of the
    /// platform's sources.
    #[derive(Default)]
    pub(crate) struct HostToolsHub {
        visit: Mutex<Option<Arc<Visit>>>,
        /// Of the on-device host that was opened last.
        home: Mutex<Option<AppHome>>,
        chat: Mutex<Option<Arc<dyn ChatFiles>>>,
    }

    impl HostToolsHub {
        /// Always ends what is open, also for the same sources: profiles, pins or the identity
        /// may have changed.
        pub(crate) fn set(&self, sources: Option<Arc<dyn HostSources>>, directory: PathBuf) {
            let next = sources.map(|sources| Arc::new(Visit::new(sources, directory)));
            let old = std::mem::replace(&mut *lock(&self.visit), next);
            if let Some(old) = old {
                old.retire();
            }
        }

        pub(crate) fn set_chat_files(&self, chat: Arc<dyn ChatFiles>) {
            *lock(&self.chat) = Some(chat);
        }

        fn visit(&self) -> Option<Arc<Visit>> {
            lock(&self.visit).clone()
        }
    }

    /// Everything that was learned from one set of sources. A retired one keeps nothing new, so
    /// a late answer never reaches its successor.
    struct Visit {
        sources: Arc<dyn HostSources>,
        /// Private directory of the transfers. It is never created here: after a reset it is
        /// gone, and a late call must not bring it back.
        directory: PathBuf,
        stop: CancellationToken,
        open: Mutex<HashMap<String, Arc<MobileFileSource>>>,
        known: tokio::sync::Mutex<Option<(Instant, Arc<Vec<MobileAssistantHost>>)>>,
        facts: Mutex<HashMap<String, Arc<HostFacts>>>,
        commands: Mutex<Option<Arc<TransferStore>>>,
        opening: tokio::sync::Mutex<()>,
    }

    #[derive(Default)]
    struct HostFacts {
        /// One question per host at a time.
        refresh: tokio::sync::Mutex<()>,
        last: Mutex<Option<(Instant, Facts)>>,
    }

    /// `None` means not known now.
    #[derive(Clone, Default)]
    struct Facts {
        online: Option<bool>,
        exports: Option<Vec<HostExport>>,
        profiles: Option<Vec<RunProfile>>,
        route_off: bool,
    }

    impl Facts {
        fn of(
            exports: Result<Vec<HostExport>, HostError>,
            profiles: Result<Vec<RunProfile>, HostError>,
        ) -> Self {
            let online = match &exports {
                Ok(_) => Some(true),
                Err(HostError::Offline) => Some(false),
                Err(_) => None,
            };
            let profiles = match profiles {
                Ok(profiles) => Some(profiles),
                // The host says that it offers this phone none.
                Err(
                    HostError::Unsupported
                    | HostError::Refused(HostRefusal::NotShared | HostRefusal::Unsupported),
                ) => Some(Vec::new()),
                Err(_) => None,
            };
            Self {
                online,
                profiles: profiles.filter(|_| exports.is_ok()),
                exports: exports.ok(),
                route_off: false,
            }
        }
    }

    impl Visit {
        fn new(sources: Arc<dyn HostSources>, directory: PathBuf) -> Self {
            Self {
                sources,
                directory,
                stop: CancellationToken::new(),
                open: Mutex::default(),
                known: tokio::sync::Mutex::default(),
                facts: Mutex::default(),
                commands: Mutex::default(),
                opening: tokio::sync::Mutex::default(),
            }
        }

        fn retire(&self) {
            // First, so that nothing is kept after the maps were emptied.
            self.stop.cancel();
            let open = std::mem::take(&mut *lock(&self.open));
            let commands = lock(&self.commands).take();
            lock(&self.facts).clear();
            for source in open.into_values() {
                source.invalidate();
            }
            drop(commands);
        }

        fn current(&self) -> Result<(), HostFail> {
            if self.stop.is_cancelled() {
                return Err(HostError::Offline.into());
            }
            Ok(())
        }

        /// A question that changes nothing.
        async fn ask<T: Send + 'static>(
            &self,
            call: impl FnOnce(&dyn HostSources) -> Result<T, HostSourceError> + Send + 'static,
        ) -> Result<T, HostFail> {
            let sources = self.sources.clone();
            let answer = tokio::select! { biased;
                () = self.stop.cancelled() => return Err(HostError::Offline.into()),
                answer = blocking(move || call(&*sources)) => answer,
            };
            match answer {
                Some(Ok(value)) => Ok(value),
                Some(Err(HostSourceError::Unanswered)) | None => Err(notice(NOT_AVAILABLE)),
                Some(Err(error)) => Err(source_fail(error)),
            }
        }

        /// Stores a transfer once. It is awaited to its end, because the answer is its only ID.
        async fn store(
            &self,
            call: impl FnOnce(&dyn HostSources) -> Result<String, HostSourceError> + Send + 'static,
        ) -> Result<String, HostFail> {
            self.current()?;
            let sources = self.sources.clone();
            blocking(move || call(&*sources))
                .await
                .unwrap_or(Err(HostSourceError::Unanswered))
                .map_err(source_fail)
        }

        async fn hosts(&self) -> Result<Arc<Vec<MobileAssistantHost>>, HostFail> {
            let mut known = self.known.lock().await;
            self.current()?;
            if let Some((at, hosts)) = known.as_ref()
                && at.elapsed() < LIST_AGE
            {
                return Ok(hosts.clone());
            }
            let hosts = Arc::new(self.ask(|sources| sources.hosts()).await?);
            if hosts.is_empty() {
                return Err(notice(NO_HOST));
            }
            *known = Some((Instant::now(), hosts.clone()));
            Ok(hosts)
        }

        /// Whether the host may be used at all. It dials nothing.
        async fn verified(&self, host: &str) -> Result<(), HostFail> {
            let hosts = self.hosts().await?;
            match hosts.iter().find(|known| known.node_id == host) {
                None => Err(notice(HOST_GONE)),
                Some(known) if known.unverified => Err(HostError::IdentityChanged.into()),
                Some(_) => Ok(()),
            }
        }

        /// The source of a verified host. It dials nothing yet.
        async fn opened(&self, host: &str) -> Result<Arc<MobileFileSource>, HostFail> {
            self.verified(host).await?;
            let open = lock(&self.open).get(host).cloned();
            if let Some(source) = open {
                return Ok(source);
            }
            let id = host.to_owned();
            let source = self.ask(move |sources| sources.source(id)).await?;
            self.keep_open(host, source)
        }

        fn keep_open(
            &self,
            host: &str,
            source: Arc<MobileFileSource>,
        ) -> Result<Arc<MobileFileSource>, HostFail> {
            let kept = {
                let mut open = lock(&self.open);
                (!self.stop.is_cancelled()).then(|| {
                    open.entry(host.to_owned())
                        .or_insert_with(|| source.clone())
                        .clone()
                })
            };
            if kept.as_ref().is_none_or(|kept| !Arc::ptr_eq(kept, &source)) {
                source.invalidate();
            }
            kept.ok_or_else(|| HostError::Offline.into())
        }

        /// The source of a verified host over the protected route, never over another one.
        async fn source(&self, host: &str) -> Result<Arc<MobileFileSource>, HostFail> {
            let source = self.opened(host).await?;
            if !source.protected_route_ready() {
                return Err(notice(ROUTE_OFF));
            }
            Ok(source)
        }

        async fn facts(&self, host: &str) -> Facts {
            let slot = lock(&self.facts)
                .entry(host.to_owned())
                .or_default()
                .clone();
            let _only_one = slot.refresh.lock().await;
            let last = lock(&slot.last).clone();
            if let Some((at, facts)) = last
                && at.elapsed() < FACTS_AGE
            {
                return facts;
            }
            let facts = self.read_facts(host).await;
            // The route may be on a moment later.
            *lock(&slot.last) = (!facts.route_off).then(|| (Instant::now(), facts.clone()));
            facts
        }

        async fn read_facts(&self, host: &str) -> Facts {
            let Ok(source) = self.opened(host).await else {
                return Facts::default();
            };
            if !source.protected_route_ready() {
                return Facts {
                    route_off: true,
                    ..Facts::default()
                };
            }
            let exports = source
                .host_call(HostError::Offline, |client| async move {
                    client.exports().await
                })
                .await;
            let profiles = match &exports {
                Ok(_) => {
                    source
                        .host_call(HostError::Offline, |client| async move {
                            client.run_profiles().await
                        })
                        .await
                }
                Err(error) => Err(*error),
            };
            Facts::of(exports, profiles)
        }

        /// The profile as it was shown last. `None` if it is not known now.
        fn profile(&self, host: &str, id: &str) -> Option<RunProfile> {
            let slot = lock(&self.facts).get(host).cloned()?;
            let last = lock(&slot.last);
            let (_, facts) = last.as_ref()?;
            facts
                .profiles
                .as_ref()?
                .iter()
                .find(|profile| profile.id == id)
                .cloned()
        }

        // --- Commands ----------------------------------------------------

        /// The records of started commands. Only one store may write, so the one of a retired
        /// visit gets a moment to close.
        async fn command_store(
            &self,
            source: &Arc<MobileFileSource>,
        ) -> Result<Arc<TransferStore>, HostFail> {
            let _only_one = self.opening.lock().await;
            let open = lock(&self.commands).clone();
            if let Some(store) = open {
                return Ok(store);
            }
            for attempt in 0..STORE_TRIES {
                if attempt > 0 {
                    tokio::time::sleep(STORE_PAUSE).await;
                }
                self.current()?;
                let (source, directory) = (source.clone(), self.directory.clone());
                let store = blocking(move || {
                    if !directory.is_dir() {
                        return Err(StoreError::Io(io::ErrorKind::NotFound));
                    }
                    source.command_store(&directory.join(COMMANDS_DIR))
                })
                .await
                .unwrap_or(Err(StoreError::Io(io::ErrorKind::Other)))
                .map_err(store_fail)?;
                if store.is_writer() {
                    return self.keep_store(Arc::new(store));
                }
            }
            Err(notice(COMMANDS_LOST))
        }

        fn keep_store(&self, store: Arc<TransferStore>) -> Result<Arc<TransferStore>, HostFail> {
            let mut slot = lock(&self.commands);
            self.current()?;
            *slot = Some(store.clone());
            Ok(store)
        }

        /// All stored commands of enrolled hosts. Those of forgotten hosts are removed.
        async fn commands(&self) -> Result<Vec<StoredCommand>, HostFail> {
            let hosts = self.hosts().await?;
            let directory = self.directory.join(COMMANDS_DIR);
            match blocking(move || directory.try_exists()).await {
                Some(Ok(true)) => {}
                Some(Ok(false)) => return Ok(Vec::new()),
                Some(Err(_)) | None => return Err(notice(COMMANDS_LOST)),
            }
            // Any verified host leads to the keys of this phone.
            let mut found = Err(notice(COMMANDS_LOST));
            for host in hosts.iter().filter(|host| !host.unverified) {
                found = self.opened(&host.node_id).await;
                if found.is_ok() {
                    break;
                }
            }
            let store = self.command_store(&found?).await?;
            let known: HashSet<String> = hosts.iter().map(|host| host.node_id.clone()).collect();
            blocking(move || {
                let mut commands = store.commands()?;
                commands.retain(|command| match command {
                    StoredCommand::Readable(record) if !known.contains(&record.host) => {
                        // What cannot be removed now is removed with the next look.
                        let _ = store.remove_command(&record.receipt.request_id);
                        false
                    }
                    StoredCommand::Readable(_) | StoredCommand::Unreadable { .. } => true,
                });
                Ok(commands)
            })
            .await
            .unwrap_or(Err(StoreError::Io(io::ErrorKind::Other)))
            .map_err(store_fail)
        }

        async fn command_output(
            &self,
            record: CommandRecord,
            stdout_from: u64,
            stderr_from: u64,
        ) -> Result<HostJob, HostFail> {
            let source = self.source(&record.host).await?;
            let receipt = record.receipt.clone();
            let output = source
                .host_call(HostError::Offline, move |client| async move {
                    client.run_status(&receipt, stdout_from, stderr_from).await
                })
                .await?;
            Ok(HostJob::Command {
                id: record.receipt.request_id,
                host: record.host,
                output,
            })
        }

        // --- Transfers ---------------------------------------------------

        async fn started(&self) -> Result<Vec<Started>, HostFail> {
            let file = self.directory.join(STARTED_FILE);
            blocking(move || read_started(&file))
                .await
                .and_then(Result::ok)
                .ok_or_else(|| notice(TRANSFERS_UNKNOWN))
        }

        /// Without the entry the transfer runs all the same, only the assistant cannot see it.
        async fn remember(&self, id: &str) {
            let (directory, id) = (self.directory.clone(), id.to_owned());
            let _ = blocking(move || remember_started(&directory, id)).await;
        }

        /// Removes attachments that no transfer needs any more. With unknown transfers it
        /// removes nothing.
        async fn tidy(&self) {
            let staging = self.directory.join(STAGING_DIR);
            let present = staging.clone();
            if blocking(move || present.is_dir()).await != Some(true) {
                return;
            }
            if let Ok(Some(transfers)) = self.ask(|sources| sources.transfers()).await {
                let now = SystemTime::now();
                let _ = blocking(move || tidy_staging(&staging, &transfers, now)).await;
            }
        }

        // --- Copies ------------------------------------------------------

        async fn host_tree(
            &self,
            host: &str,
            origin: &FileOrigin,
            revision: String,
            kind: EntryKind,
            size: Option<u64>,
        ) -> Result<HostTree, HostFail> {
            let EntryKind::Directory = kind else {
                self.verified(host).await?;
                return Ok(HostTree {
                    folders: Vec::new(),
                    files: vec![HostLeaf {
                        path: String::new(),
                        revision,
                        size,
                    }],
                });
            };
            let source = self.source(host).await?;
            let folder = origin.clone();
            let listing = source
                .host_call(HostError::Offline, move |client| async move {
                    client.folder_files(&folder).await
                })
                .await?;
            if listing.left_out || listing.unreachable > 0 {
                return Err(notice(INCOMPLETE_FOLDER));
            }
            let below = format!("{}/", origin.path);
            let relative = |path: &str| {
                path.strip_prefix(&below)
                    .filter(|path| !path.is_empty())
                    .map(str::to_owned)
                    .ok_or(HostError::Protocol)
            };
            // The target folder itself comes first.
            let mut folders = vec![String::new()];
            for folder in &listing.folders {
                folders.push(relative(folder)?);
            }
            let files = listing
                .files
                .into_iter()
                .map(|file| {
                    Ok(HostLeaf {
                        path: relative(&file.path)?,
                        revision: file.revision,
                        size: file.size,
                    })
                })
                .collect::<Result<_, HostError>>()?;
            Ok(HostTree { folders, files })
        }

        async fn start_copy(
            &self,
            chat: Option<Arc<dyn ChatFiles>>,
            session: SessionId,
            order: CopyOrder,
        ) -> Result<String, HostFail> {
            match (order.from, order.to) {
                (
                    CopyFrom::Host {
                        host,
                        origin,
                        revision,
                        kind,
                        size,
                    },
                    CopyTo::Host {
                        host: to,
                        target,
                        rule,
                    },
                ) => {
                    self.verified(&to).await?;
                    let tree = self.host_tree(&host, &origin, revision, kind, size).await?;
                    let copy = MobileCopy {
                        from: host,
                        to,
                        name: last_name(&origin.path),
                        folders: tree
                            .folders
                            .iter()
                            .map(|path| on_host(&target, path))
                            .collect::<Result<_, _>>()?,
                        files: tree
                            .files
                            .into_iter()
                            .map(|file| {
                                Ok(MobileCopyFile {
                                    origin: on_host(&origin, &file.path)?,
                                    revision: file.revision,
                                    size: file.size,
                                    target: on_host(&target, &file.path)?,
                                    rule: target_rule(&rule),
                                })
                            })
                            .collect::<Result<_, HostFail>>()?,
                    };
                    self.store(move |sources| sources.copy(copy)).await
                }
                (
                    CopyFrom::Host {
                        host,
                        origin,
                        revision,
                        kind,
                        size,
                    },
                    CopyTo::Workspace { place, rule },
                ) => {
                    let tree = self.host_tree(&host, &origin, revision, kind, size).await?;
                    let download = MobileDownload {
                        host,
                        name: last_name(&origin.path),
                        folders: tree
                            .folders
                            .iter()
                            .map(|path| into_workspace(&place, path))
                            .collect::<Result<_, _>>()?,
                        files: tree
                            .files
                            .into_iter()
                            .map(|file| {
                                Ok(MobileDownloadFile {
                                    origin: on_host(&origin, &file.path)?,
                                    revision: file.revision,
                                    size: file.size,
                                    place: into_workspace(&place, &file.path)?,
                                    rule: rule.into(),
                                })
                            })
                            .collect::<Result<_, HostFail>>()?,
                    };
                    self.store(move |sources| sources.download(download)).await
                }
                (CopyFrom::Workspace(place), CopyTo::Host { host, target, rule }) => {
                    self.verified(&host).await?;
                    let name = place
                        .path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .ok_or(LocalError::Failed)?
                        .to_owned();
                    let looked = place.clone();
                    let tree = blocking(move || local_tree(&looked))
                        .await
                        .unwrap_or_else(|| Err(LocalError::Failed.into()))?;
                    let upload = MobileUpload {
                        host,
                        name,
                        folders: tree
                            .folders
                            .iter()
                            .map(|path| on_host(&target, path))
                            .collect::<Result<_, _>>()?,
                        files: tree
                            .files
                            .iter()
                            .map(|path| {
                                Ok(MobileUploadFile {
                                    place: workspace_place(&place, path)?,
                                    target: on_host(&target, path)?,
                                    rule: target_rule(&rule),
                                })
                            })
                            .collect::<Result<_, HostFail>>()?,
                    };
                    self.store(move |sources| sources.upload(upload)).await
                }
                (CopyFrom::Attachment(name), CopyTo::Host { host, target, rule }) => {
                    self.verified(&host).await?;
                    let chat = chat.ok_or_else(|| notice(NO_ATTACHMENTS))?;
                    self.upload_attachment(&*chat, session, name, host, target, &rule)
                        .await
                }
                (CopyFrom::Workspace(_) | CopyFrom::Attachment(_), CopyTo::Workspace { .. }) => {
                    Err(LocalError::Failed.into())
                }
            }
        }

        async fn upload_attachment(
            &self,
            chat: &dyn ChatFiles,
            session: SessionId,
            name: String,
            host: String,
            target: FileOrigin,
            rule: &TargetRule,
        ) -> Result<String, HostFail> {
            let folder = self.directory.join(STAGING_DIR).join(random_id()?);
            let (directory, created) = (self.directory.clone(), folder.clone());
            self.current()?;
            blocking(move || {
                if !directory.is_dir() {
                    return Err(LocalError::Gone);
                }
                create_private_dir(&directory.join(STAGING_DIR))
                    .and_then(|()| create_private_dir(&created))
                    .map_err(|_| LocalError::Failed)
            })
            .await
            .unwrap_or(Err(LocalError::Failed))?;
            let staged = LocalPlace {
                root: folder.clone(),
                path: PathBuf::from(STAGED_DATA),
            };
            let stored = async {
                chat.fetch(session, name.clone(), folder.join(STAGED_DATA))
                    .await?;
                let upload = MobileUpload {
                    host,
                    name,
                    folders: Vec::new(),
                    files: vec![MobileUploadFile {
                        place: workspace_place(&staged, "")?,
                        target: on_host(&target, "")?,
                        rule: target_rule(rule),
                    }],
                };
                self.store(move |sources| sources.upload(upload)).await
            }
            .await;
            match &stored {
                Ok(id) => {
                    let id = id.clone();
                    let _ = blocking(move || {
                        write_private_atomic(&folder.join(STAGED_TRANSFER), id.as_bytes())
                    })
                    .await;
                }
                // It may have been stored; the next clean-up decides after its time.
                Err(HostFail::Host(HostError::Unanswered)) => {}
                Err(_) => {
                    let _ = blocking(move || std::fs::remove_dir_all(folder)).await;
                }
            }
            stored
        }
    }

    // --- Copies: names and places ----------------------------------------

    /// Paths are relative to what is copied; the empty one is the source itself.
    struct HostTree {
        folders: Vec<String>,
        files: Vec<HostLeaf>,
    }

    struct HostLeaf {
        path: String,
        revision: String,
        size: Option<u64>,
    }

    #[derive(Debug, Default, PartialEq, Eq)]
    struct LocalTree {
        folders: Vec<String>,
        files: Vec<String>,
    }

    fn last_name(path: &str) -> String {
        path.rsplit('/').next().unwrap_or(path).to_owned()
    }

    fn on_host(base: &FileOrigin, relative: &str) -> Result<MobileFilePath, HostFail> {
        let path = if relative.is_empty() {
            base.path.clone()
        } else {
            format!("{}/{relative}", base.path)
        };
        if !valid_path(&path) {
            return Err(notice(LONG_PATH));
        }
        Ok(MobileFilePath {
            export: base.export.clone(),
            path,
        })
    }

    fn workspace_place(base: &LocalPlace, relative: &str) -> Result<String, HostFail> {
        Place::text(&base.root, &base.path.join(relative)).ok_or_else(|| LocalError::Failed.into())
    }

    fn into_workspace(base: &LocalPlace, relative: &str) -> Result<String, HostFail> {
        if is_protected(&base.path.join(relative)) {
            return Err(notice(PROTECTED));
        }
        workspace_place(base, relative)
    }

    fn target_rule(rule: &TargetRule) -> MobileTargetRule {
        match rule {
            TargetRule::NewOnly => MobileTargetRule::NewOnly,
            TargetRule::Skip => MobileTargetRule::Skip,
            TargetRule::KeepBoth => MobileTargetRule::KeepBoth,
            TargetRule::Replace { revision, digest } => MobileTargetRule::Replace {
                revision: revision.clone(),
                digest: digest.map(|digest| digest.to_vec()),
            },
        }
    }

    /// Everything of a workspace folder or nothing: a part left out would look like a complete
    /// copy.
    fn local_tree(place: &LocalPlace) -> Result<LocalTree, HostFail> {
        let failed = |error: io::Error| local_fail(&error);
        let root = open_dir_nofollow(&place.root).map_err(failed)?;
        let source =
            open_beneath(root.as_fd(), &place.path, OpenMode::read_only()).map_err(failed)?;
        let metadata = source.metadata().map_err(failed)?;
        if metadata.is_file() {
            return Ok(LocalTree {
                folders: Vec::new(),
                files: vec![String::new()],
            });
        }
        let limits = WalkLimits {
            max_depth: MAX_FOLDER_DEPTH,
            max_entries: MAX_FOLDER_ENTRIES,
            deadline: None,
        };
        let mut tree = LocalTree {
            folders: vec![String::new()],
            files: Vec::new(),
        };
        let mut walk = walk_beneath_fd(OwnedFd::from(source), limits).map_err(failed)?;
        for entry in walk.by_ref() {
            let entry = entry.map_err(|_| notice(UNUSABLE_FOLDER))?;
            let path = entry
                .rel_path
                .to_str()
                .ok_or_else(|| notice(UNUSABLE_FOLDER))?
                .to_owned();
            match entry.entry_type {
                EntryType::Dir => tree.folders.push(path),
                EntryType::File => tree.files.push(path),
                EntryType::Symlink | EntryType::Other => return Err(notice(UNUSABLE_FOLDER)),
            }
        }
        if walk.stopped().is_some() {
            return Err(notice(UNUSABLE_FOLDER));
        }
        Ok(tree)
    }

    // --- Transfers of the assistant --------------------------------------

    /// A transfer that the assistant started. The owner's own ones are never shown to it.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Started {
        id: String,
        started_ms: u64,
    }

    fn read_started(file: &Path) -> io::Result<Vec<Started>> {
        match std::fs::read(file) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|_| io::ErrorKind::InvalidData.into())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    fn remember_started(directory: &Path, id: String) -> io::Result<()> {
        let _only_one = lock(&STARTED);
        if !directory.is_dir() {
            return Ok(());
        }
        let file = directory.join(STARTED_FILE);
        let mut started = match read_started(&file) {
            // Nobody can read it again.
            Err(error) if error.kind() == io::ErrorKind::InvalidData => Vec::new(),
            read => read?,
        };
        started.retain(|known| known.id != id);
        started.push(Started {
            id,
            started_ms: now_ms(),
        });
        let extra = started.len().saturating_sub(MAX_STARTED);
        started.drain(..extra);
        let bytes = serde_json::to_vec(&started).map_err(io::Error::other)?;
        write_private_atomic(&file, &bytes).map_err(|_| io::ErrorKind::Other.into())
    }

    fn tidy_staging(
        staging: &Path,
        transfers: &[MobileTransfer],
        now: SystemTime,
    ) -> io::Result<()> {
        let older = |path: &Path, age: Duration| {
            std::fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|changed| now.duration_since(changed).ok())
                .is_some_and(|elapsed| elapsed > age)
        };
        for entry in std::fs::read_dir(staging)? {
            let folder = entry?.path();
            let marker = folder.join(STAGED_TRANSFER);
            let done = match std::fs::read_to_string(&marker) {
                Ok(id) => match transfers.iter().find(|transfer| transfer.id == id) {
                    Some(transfer) => matches!(
                        transfer.state,
                        MobileTransferState::Done
                            | MobileTransferState::Failed {
                                can_resume: false,
                                ..
                            }
                    ),
                    None => older(&marker, STAGING_SETTLE),
                },
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    older(&folder, STAGING_KEEP)
                }
                Err(_) => false,
            };
            if done {
                let _ = std::fs::remove_dir_all(&folder);
            }
        }
        Ok(())
    }

    /// `None` stays `None`: what is not known is never zero.
    fn transfer_view(transfer: MobileTransfer) -> TransferView {
        let count = |count: Option<u64>| count.and_then(|count| usize::try_from(count).ok());
        TransferView {
            id: transfer.id,
            kind: transfer.kind.map(|kind| match kind {
                MobileTransferKind::Download => TransferKind::Download,
                MobileTransferKind::Upload => TransferKind::Upload,
                MobileTransferKind::Copy => TransferKind::Copy,
            }),
            name: transfer.name,
            state: match transfer.state {
                MobileTransferState::Queued => TransferState::Queued,
                MobileTransferState::Running => TransferState::Running,
                MobileTransferState::WaitingNetwork => TransferState::WaitingNetwork,
                MobileTransferState::WaitingUnlock => TransferState::WaitingUnlock,
                MobileTransferState::Paused => TransferState::Paused,
                MobileTransferState::Checking => TransferState::Checking,
                MobileTransferState::Saving => TransferState::Saving,
                MobileTransferState::Done => TransferState::Done,
                MobileTransferState::Failed { reason, .. } => {
                    TransferState::Failed(fail_reason(reason))
                }
            },
            bytes_done: transfer.bytes_done,
            bytes_total: transfer.bytes_total,
            bytes_per_second: transfer.bytes_per_second,
            files_total: count(transfer.files_total),
            files_done: count(transfer.files_done),
            files_skipped: count(transfer.files_skipped),
            files_failed: count(transfer.files_failed),
            folders_failed: count(transfer.folders_failed),
        }
    }

    fn fail_reason(reason: MobileTransferFailure) -> FailReason {
        match reason {
            MobileTransferFailure::SourceChanged => FailReason::SourceChanged,
            MobileTransferFailure::TargetChanged => FailReason::TargetChanged,
            MobileTransferFailure::Exists => FailReason::Exists,
            MobileTransferFailure::NotShared => FailReason::NotShared,
            MobileTransferFailure::NotWritable => FailReason::NotWritable,
            MobileTransferFailure::Integrity => FailReason::Integrity,
            MobileTransferFailure::Damaged => FailReason::Damaged,
            MobileTransferFailure::NewerStore => FailReason::NewerStore,
            MobileTransferFailure::KeyLost => FailReason::KeyLost,
            MobileTransferFailure::NoSpace => FailReason::NoSpace,
            MobileTransferFailure::HostNoSpace => FailReason::HostNoSpace,
            MobileTransferFailure::TooLarge => FailReason::TooLarge,
            MobileTransferFailure::PlaceGone => FailReason::PlaceGone,
            MobileTransferFailure::LocalFile => FailReason::LocalFile,
            MobileTransferFailure::HostGone => FailReason::HostGone,
            MobileTransferFailure::IdentityChanged => FailReason::IdentityChanged,
            MobileTransferFailure::VisitRefused => FailReason::VisitRefused,
            MobileTransferFailure::Unsupported => FailReason::Unsupported,
            MobileTransferFailure::Conflict => FailReason::Conflict,
            MobileTransferFailure::OutcomeUnknown => FailReason::OutcomeUnknown,
            MobileTransferFailure::HostRefused => FailReason::HostRefused,
            MobileTransferFailure::Protocol => FailReason::Protocol,
        }
    }

    // --- Commands --------------------------------------------------------

    /// The digest that the host computes for the same command, and what is sent.
    fn prepared(
        host: &str,
        profile: RunProfile,
        folder: &str,
        command: HostCommand,
    ) -> Result<([u8; 32], RunCommand), HostError> {
        let node = NodeId::try_from_str(host).map_err(|_| HostError::Invalid)?;
        let folder = folder.to_owned();
        let (digest, command) = match command {
            HostCommand::Fixed(argv) => {
                let spec = CommandSpec {
                    node,
                    profile: profile.id,
                    cwd: folder,
                    argv: argv.clone(),
                };
                (spec.digest(), RunCommand::Argv { argv })
            }
            HostCommand::Shell(line) => {
                let line = line.line().to_owned();
                let digest = shell_digest(node, profile, folder, line.clone())?;
                (Ok(digest), RunCommand::Shell { line })
            }
        };
        Ok((digest.map_err(|_| HostError::Invalid)?, command))
    }

    fn shell_digest(
        node: NodeId,
        profile: RunProfile,
        folder: String,
        line: String,
    ) -> Result<[u8; 32], HostError> {
        // An older host does not name it, and without it the digest cannot be right.
        let interpreter = profile.interpreter.ok_or(HostError::Unsupported)?;
        ExpressionProfile {
            id: profile.id,
            account: profile.account,
            cwds: profile.folders,
            interpreter,
        }
        .spec(node, folder, line)
        .and_then(|spec| spec.digest())
        .map_err(|_| HostError::Invalid)
    }

    /// The IDs of old commands that make room for a new one. What cannot be read is never among
    /// them, because its age and its host are not known.
    fn outdated(commands: Vec<StoredCommand>, now_ms: u64) -> Vec<String> {
        let mut readable: Vec<CommandRecord> = commands
            .into_iter()
            .filter_map(|command| match command {
                StoredCommand::Readable(record) => Some(record),
                StoredCommand::Unreadable { .. } => None,
            })
            .collect();
        readable.sort_by_key(|record| std::cmp::Reverse(record.started_ms));
        readable
            .into_iter()
            .skip(KEPT_COMMANDS)
            .filter(|record| {
                let age = Duration::from_millis(now_ms.saturating_sub(record.started_ms));
                age > COMMAND_KEEP
            })
            .map(|record| record.receipt.request_id)
            .collect()
    }

    /// A full store first loses its old records. Nothing was sent yet, so storing again is safe.
    fn record_command(store: &TransferStore, record: &CommandRecord) -> Result<(), StoreError> {
        match store.put_command(record) {
            Err(StoreError::TooMany) => {
                for id in outdated(store.commands()?, record.started_ms) {
                    store.remove_command(&id)?;
                }
                store.put_command(record)
            }
            stored => stored,
        }
    }

    /// Stores the record and only then sends the start, once. Its ID is returned whenever the
    /// command may have run.
    async fn launch(
        store: Arc<TransferStore>,
        record: CommandRecord,
        send: impl Future<Output = Result<RunOutput, HostError>>,
    ) -> Result<String, HostFail> {
        let id = record.receipt.request_id.clone();
        let writer = store.clone();
        blocking(move || record_command(&writer, &record))
            .await
            .unwrap_or(Err(StoreError::Io(io::ErrorKind::Other)))
            .map_err(store_fail)?;
        match send.await {
            Ok(_)
            | Err(
                HostError::Unanswered
                | HostError::Protocol
                | HostError::Refused(HostRefusal::OutcomeUnknown),
            ) => Ok(id),
            // Certainly not started.
            Err(error) => {
                let _ = blocking(move || store.remove_command(&id)).await;
                Err(error.into())
            }
        }
    }

    /// Closes the window of a line when nobody waits for its answer any more.
    struct OpenLine {
        sources: Arc<dyn HostSources>,
        id: Option<String>,
    }

    impl Drop for OpenLine {
        fn drop(&mut self) {
            let Some(id) = self.id.take() else {
                return;
            };
            let sources = self.sources.clone();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn_blocking(move || sources.withdraw_line(id));
            }
        }
    }

    // --- Tools -----------------------------------------------------------

    /// The owner's hosts for the tools of one on-device host.
    struct PhoneHosts {
        hub: Arc<HostToolsHub>,
        home: AppHome,
    }

    impl PhoneHosts {
        /// The first step of every call. The switch counts as it is now.
        fn visit(&self, effect: bool) -> Result<Arc<Visit>, HostFail> {
            match (self.home.host_tools_mode(), effect) {
                (MobileHostToolsMode::Off, _) => return Err(notice(SWITCHED_OFF)),
                (MobileHostToolsMode::Read, true) => return Err(notice(READ_ONLY)),
                (MobileHostToolsMode::Read, false) | (MobileHostToolsMode::ReadAndChange, _) => {}
            }
            self.hub.visit().ok_or_else(|| notice(NOT_AVAILABLE))
        }

        /// The last look before something is stored or sent.
        fn still(&self, visit: &Visit) -> Result<(), HostFail> {
            self.visit(true)?;
            visit.current()
        }

        async fn entries(&self) -> Result<Vec<HostEntry>, HostFail> {
            let visit = self.visit(false)?;
            let hosts = visit.hosts().await?;
            let deadline = tokio::time::Instant::now() + HOSTS_WAIT;
            let questions: Vec<_> = hosts
                .iter()
                .map(|host| {
                    (!host.unverified).then(|| {
                        let (visit, id) = (visit.clone(), host.node_id.clone());
                        tokio::spawn(async move { visit.facts(&id).await })
                    })
                })
                .collect();
            let mut entries = Vec::with_capacity(hosts.len());
            let mut route_off = false;
            for (host, question) in hosts.iter().zip(questions) {
                // A question that takes longer goes on for the next call.
                let facts = match question {
                    Some(question) => timeout_at(deadline, question)
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or_default(),
                    None => Facts::default(),
                };
                route_off |= facts.route_off;
                entries.push(HostEntry {
                    id: host.node_id.clone(),
                    name: if host.name.trim().is_empty() {
                        host.node_id.clone()
                    } else {
                        host.name.clone()
                    },
                    online: facts.online,
                    exports: facts.exports,
                    profiles: facts.profiles,
                });
            }
            visit.current()?;
            if route_off && entries.iter().all(|entry| entry.online.is_none()) {
                return Err(notice(ROUTE_OFF));
            }
            Ok(entries)
        }

        async fn read<T, W>(
            &self,
            host: &str,
            call: impl FnOnce(Arc<HostClient>) -> W + Send + 'static,
        ) -> Result<T, HostFail>
        where
            T: Send + 'static,
            W: Future<Output = Result<T, HostError>> + Send + 'static,
        {
            let source = self.visit(false)?.source(host).await?;
            Ok(source.host_call(HostError::Offline, call).await?)
        }

        async fn changed(&self, host: &str, change: Change) -> Result<ChangeResult, HostFail> {
            let visit = self.visit(true)?;
            let source = visit.source(host).await?;
            self.still(&visit)?;
            Ok(source
                .host_call(HostError::Unanswered, move |client| async move {
                    client.change(&change).await
                })
                .await?)
        }

        async fn copied(&self, session: SessionId, order: CopyOrder) -> Result<String, HostFail> {
            let visit = self.visit(true)?;
            visit.tidy().await;
            self.still(&visit)?;
            let chat = lock(&self.hub.chat).clone();
            let id = visit.start_copy(chat, session, order).await?;
            visit.remember(&id).await;
            Ok(id)
        }

        async fn started(&self, host: &str, order: RunOrder) -> Result<String, HostFail> {
            let visit = self.visit(true)?;
            let source = visit.source(host).await?;
            let profile = visit
                .profile(host, &order.profile)
                .ok_or(HostError::Offline)?;
            let RunOrder {
                profile: id,
                folder,
                command,
            } = order;
            let (digest, command) = prepared(host, profile, &folder, command)?;
            // An unreachable host is found out before there is anything to record.
            source
                .host_call(
                    HostError::Offline,
                    |client| async move { client.open().await },
                )
                .await?;
            let store = visit.command_store(&source).await?;
            let receipt = Receipt {
                request_id: random_id()?,
                digest,
            };
            let record = CommandRecord {
                host: host.to_owned(),
                receipt: receipt.clone(),
                profile: id.clone(),
                folder: folder.clone(),
                started_ms: now_ms(),
            };
            self.still(&visit)?;
            let send = source.host_call(HostError::Unanswered, move |client| async move {
                client.run_start(&receipt, &id, &folder, command).await
            });
            launch(store, record, send).await
        }

        async fn jobs(
            &self,
            id: Option<&str>,
            stdout_from: u64,
            stderr_from: u64,
        ) -> Result<Vec<HostJob>, HostFail> {
            let visit = self.visit(false)?;
            visit.hosts().await?;
            let started = visit.started().await?;
            let Some(id) = id else {
                return recent(&visit, started).await;
            };
            if started.iter().any(|known| known.id == id) {
                let transfers = visit.ask(|sources| sources.transfers()).await?;
                let transfer = transfers
                    .ok_or_else(|| notice(TRANSFERS_UNKNOWN))?
                    .into_iter()
                    .find(|transfer| transfer.id == id)
                    .ok_or(HostFail::UnknownJob)?;
                return Ok(vec![HostJob::Transfer(transfer_view(transfer))]);
            }
            for command in visit.commands().await? {
                match command {
                    StoredCommand::Readable(record) if record.receipt.request_id == id => {
                        let job = visit
                            .command_output(record, stdout_from, stderr_from)
                            .await?;
                        return Ok(vec![job]);
                    }
                    StoredCommand::Unreadable { request_id, .. } if request_id == id => {
                        return Err(notice(RECORD_UNREADABLE));
                    }
                    StoredCommand::Readable(_) | StoredCommand::Unreadable { .. } => {}
                }
            }
            Err(HostFail::UnknownJob)
        }

        async fn confirmed(&self, proposal: ShellProposal) -> Confirmation {
            let (Ok(visit), Ok(id)) = (self.visit(true), random_id()) else {
                return Confirmation::NoPerson;
            };
            let line = MobileHostLine {
                id: id.clone(),
                host_id: proposal.host_id.clone(),
                host_name: proposal.host_name,
                account: proposal.account.clone(),
                profile: proposal.profile.clone(),
                folder: proposal.folder.clone(),
                line: proposal.line,
            };
            let mut open = OpenLine {
                sources: visit.sources.clone(),
                id: Some(id),
            };
            let sources = visit.sources.clone();
            let answer = tokio::select! { biased;
                () = visit.stop.cancelled() => return Confirmation::NoPerson,
                answer = blocking(move || sources.confirm_line(line)) => answer,
            };
            open.id = None;
            // The person saw this account and folder; the switch may be lower by now.
            let unchanged = visit
                .profile(&proposal.host_id, &proposal.profile)
                .is_some_and(|profile| {
                    matches!(profile.mode, RunMode::Shell)
                        && profile.account == proposal.account
                        && profile.folders.contains(&proposal.folder)
                });
            match answer {
                Some(Ok(MobileHostLineAnswer::Declined)) => Confirmation::Declined,
                Some(Ok(MobileHostLineAnswer::Confirmed))
                    if unchanged && self.still(&visit).is_ok() =>
                {
                    Confirmation::Confirmed
                }
                Some(Ok(MobileHostLineAnswer::Confirmed | MobileHostLineAnswer::NoPerson))
                | Some(Err(_))
                | None => Confirmation::NoPerson,
            }
        }
    }

    /// The newest commands and transfers. A state that is not known now is never left out in
    /// silence.
    async fn recent(visit: &Arc<Visit>, started: Vec<Started>) -> Result<Vec<HostJob>, HostFail> {
        enum Job {
            Command(CommandRecord),
            Transfer(String),
        }
        let mut unknown = Vec::new();
        let mut jobs: Vec<(u64, Job)> = Vec::new();
        for command in visit.commands().await? {
            match command {
                StoredCommand::Readable(record) => {
                    jobs.push((record.started_ms, Job::Command(record)));
                }
                StoredCommand::Unreadable { request_id, .. } => unknown.push(request_id),
            }
        }
        jobs.extend(
            started
                .into_iter()
                .map(|known| (known.started_ms, Job::Transfer(known.id))),
        );
        jobs.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        jobs.truncate(MAX_JOBS_SHOWN);

        let wanted = jobs.iter().any(|(_, job)| matches!(job, Job::Transfer(_)));
        let transfers = if wanted {
            visit
                .ask(|sources| sources.transfers())
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let deadline = tokio::time::Instant::now() + HOSTS_WAIT;
        let asked: Vec<_> = jobs
            .into_iter()
            .map(|(_, job)| match job {
                Job::Command(record) => {
                    let (visit, id) = (visit.clone(), record.receipt.request_id.clone());
                    let question =
                        tokio::spawn(async move { visit.command_output(record, 0, 0).await });
                    (id, Some(question))
                }
                Job::Transfer(id) => (id, None),
            })
            .collect();
        let mut found = Vec::new();
        let mut readable = Vec::new();
        for (id, question) in asked {
            let job = match (question, &transfers) {
                (Some(question), _) => timeout_at(deadline, question)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .and_then(Result::ok),
                (None, Some(transfers)) => {
                    match transfers.iter().find(|transfer| transfer.id == id) {
                        Some(transfer) => Some(HostJob::Transfer(transfer_view(transfer.clone()))),
                        // The owner removed it from the list.
                        None => continue,
                    }
                }
                (None, None) => None,
            };
            match job {
                Some(job) => {
                    found.push(job);
                    readable.push(id);
                }
                None => unknown.push(id),
            }
        }
        visit.current()?;
        if unknown.is_empty() {
            return Ok(found);
        }
        unknown.truncate(MAX_JOBS_SHOWN);
        let mut text = format!(
            "The state of these commands or transfers cannot be read now: {}. They may have \
             happened. Never start them again; ask later.",
            unknown.join(", ")
        );
        if !readable.is_empty() {
            text.push_str(&format!(
                " Call hosts.status with one of these ids to read the others: {}.",
                readable.join(", ")
            ));
        }
        Err(HostFail::Notice(text))
    }

    impl HostFiles for PhoneHosts {
        fn hosts(&self) -> HostFuture<'_, Vec<HostEntry>> {
            Box::pin(self.entries())
        }

        fn find<'a>(&'a self, host: &'a str, query: &'a HostQuery) -> HostFuture<'a, SearchResult> {
            let query = query.clone();
            Box::pin(self.read(host, move |client| async move {
                client
                    .search(
                        &query.export,
                        query.path.as_deref(),
                        query.name.as_deref(),
                        query.text.as_deref(),
                    )
                    .await
            }))
        }

        fn stat<'a>(&'a self, host: &'a str, origin: &'a FileOrigin) -> HostFuture<'a, FileRow> {
            let origin = origin.clone();
            Box::pin(self.read(
                host,
                move |client| async move { client.stat(&origin).await },
            ))
        }

        fn read_text<'a>(
            &'a self,
            host: &'a str,
            origin: &'a FileOrigin,
            offset: u64,
        ) -> HostFuture<'a, TextPiece> {
            let origin = origin.clone();
            Box::pin(self.read(host, move |client| async move {
                client.read_text(&origin, offset).await
            }))
        }

        fn change<'a>(&'a self, host: &'a str, change: &'a Change) -> HostFuture<'a, ChangeResult> {
            Box::pin(self.changed(host, change.clone()))
        }

        fn copy<'a>(
            &'a self,
            context: &'a ToolExecutionContext,
            order: CopyOrder,
        ) -> HostFuture<'a, String> {
            Box::pin(self.copied(context.session_id().clone(), order))
        }

        fn run<'a>(&'a self, host: &'a str, order: RunOrder) -> HostFuture<'a, String> {
            Box::pin(self.started(host, order))
        }

        fn status<'a>(
            &'a self,
            id: Option<&'a str>,
            stdout_from: u64,
            stderr_from: u64,
        ) -> HostFuture<'a, Vec<HostJob>> {
            Box::pin(self.jobs(id, stdout_from, stderr_from))
        }

        fn confirm_expression<'a>(
            &'a self,
            _context: &'a ToolExecutionContext,
            proposal: &'a ShellProposal,
        ) -> Pin<Box<dyn Future<Output = Confirmation> + Send + 'a>> {
            Box::pin(self.confirmed(proposal.clone()))
        }
    }

    /// Mounts the `hosts.*` tools on every hosted session.
    pub(crate) struct HostToolsContributor {
        hub: Arc<HostToolsHub>,
        home: AppHome,
    }

    impl HostToolsContributor {
        pub(crate) fn new(hub: Arc<HostToolsHub>, home: AppHome) -> Self {
            *lock(&hub.home) = Some(home.clone());
            Self { hub, home }
        }

        /// While the switch is off the reading tools say where it is.
        fn provider(&self) -> HostToolProvider {
            let provider = HostToolProvider::new(Arc::new(PhoneHosts {
                hub: self.hub.clone(),
                home: self.home.clone(),
            }))
            .with_note(NOTE);
            match self.home.host_tools_mode() {
                MobileHostToolsMode::Off | MobileHostToolsMode::Read => provider.reading_only(),
                MobileHostToolsMode::ReadAndChange => provider,
            }
        }
    }

    impl AssemblyContributor for HostToolsContributor {
        fn contribute(
            &self,
            _inputs: &AssemblyInputs<'_>,
            parts: &mut AssemblyParts,
        ) -> RuntimeResult<()> {
            let registry = std::mem::take(&mut parts.registry);
            parts.registry = registry.tool_provider(Arc::new(self.provider()));
            Ok(())
        }
    }

    // --- Approval window -------------------------------------------------

    /// What the approval window shows about a waiting call. `None` for a call without effect.
    pub(crate) async fn review(
        hub: Arc<HostToolsHub>,
        tool: String,
        arguments: serde_json::Value,
    ) -> Option<MobileHostReview> {
        let home = lock(&hub.home).clone()?;
        let files = PhoneHosts { hub, home };
        review_with(&files, tool, arguments).await
    }

    async fn review_with(
        files: &dyn HostFiles,
        tool: String,
        arguments: serde_json::Value,
    ) -> Option<MobileHostReview> {
        let call = ToolCall {
            id: ToolCallId::new(),
            name: ToolName::new(tool),
            arguments,
        };
        Some(match harw_tool_hosts::question(files, &call).await? {
            Ok(question) => MobileHostReview::Ready {
                question: question.into(),
            },
            Err(detail) => MobileHostReview::Refused { detail },
        })
    }

    impl From<HostAction> for MobileHostAction {
        fn from(action: HostAction) -> Self {
            match action {
                HostAction::EditFile => Self::EditFile,
                HostAction::CreateFile => Self::CreateFile,
                HostAction::CreateFolder => Self::CreateFolder,
                HostAction::Rename => Self::Rename,
                HostAction::Move => Self::Move,
                HostAction::Delete => Self::Delete,
                HostAction::Restore => Self::Restore,
                HostAction::Purge => Self::Purge,
                HostAction::Copy => Self::Copy,
                HostAction::Run => Self::Run,
            }
        }
    }

    impl From<QuestionPlace> for MobileHostPlace {
        fn from(place: QuestionPlace) -> Self {
            Self {
                kind: match place.kind {
                    PlaceKind::Host { name, id, export } => {
                        MobileHostPlaceKind::Host { name, id, export }
                    }
                    PlaceKind::Workspace => MobileHostPlaceKind::Workspace,
                    PlaceKind::Attachment => MobileHostPlaceKind::Attachment,
                },
                path: place.path,
            }
        }
    }

    impl From<HostQuestion> for MobileHostQuestion {
        fn from(question: HostQuestion) -> Self {
            let preview = |changes: TextPreview| MobileTextPreview {
                diff: changes.diff,
                added: changes.added,
                removed: changes.removed,
                shortened: changes.shortened,
            };
            Self {
                action: question.action.into(),
                host: question.host,
                host_id: question.host_id,
                path: question.path.map(Into::into),
                target: question.target.map(Into::into),
                replaces: question.replaces,
                include_hidden: question.include_hidden,
                changes: question.changes.map(preview),
                account: question.account,
                profile: question.profile,
                folder: question.folder,
                command: question.command,
                permanent: question.permanent,
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::mpsc;

        use harw_local_host::ext::{ToolProvider, ToolSpec};
        use harw_protocol::operator_command::OWNER_HOST_CWD;
        use harw_sealed_files::store::KeyWrap;
        use harw_tool_hosts::{HOST_READ_TOOLS, HOSTS_EDIT_TOOL, HOSTS_READ_TOOL};
        use harw_types::ContentDigest;
        use zeroize::Zeroizing;

        use super::*;
        use crate::{MobileCore, ServerProfile};

        type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

        const ONION: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443";
        const HOST: &str = "node-one";

        /// Hosts of a platform without any network.
        #[derive(Default)]
        struct Platform {
            hosts: Vec<MobileAssistantHost>,
            core: Option<Arc<MobileCore>>,
            /// The list is given only after this was dropped or used.
            hold: Mutex<Option<mpsc::Receiver<()>>>,
            asked: AtomicUsize,
            sources: AtomicUsize,
            transfers: Option<Vec<MobileTransfer>>,
            line: Option<MobileHostLineAnswer>,
            /// Is switched off while the line is shown.
            lowered: Option<AppHome>,
            stored: AtomicUsize,
        }

        fn profile(second: bool) -> Result<ServerProfile, crate::MobileError> {
            let seed = [1 + u8::from(second); 32];
            let (owner, _) = crate::identity::restore_identity(&seed, "Host".into())?;
            Ok(ServerProfile {
                version: 1,
                label: "Host".into(),
                endpoint: String::new(),
                server_node_id: owner.node_id,
                server_public_key_hex: owner.public_key_hex,
                onion: Some(ONION.into()),
                admin_url: None,
                owner_status_hub: None,
            })
        }

        impl HostSources for Platform {
            fn hosts(&self) -> Result<Vec<MobileAssistantHost>, HostSourceError> {
                self.asked.fetch_add(1, Ordering::SeqCst);
                let hold = lock(&self.hold).take();
                if let Some(hold) = hold {
                    let _ = hold.recv();
                }
                Ok(self.hosts.clone())
            }

            fn source(&self, _: String) -> Result<Arc<MobileFileSource>, HostSourceError> {
                self.sources.fetch_add(1, Ordering::SeqCst);
                let core = self.core.as_ref().ok_or(HostSourceError::Unavailable)?;
                let (Ok(anchor), Ok(target)) = (profile(false), profile(true)) else {
                    return Err(HostSourceError::Unavailable);
                };
                core.cloud_file_source(anchor, target)
                    .map_err(|_| HostSourceError::Unavailable)
            }

            fn download(&self, _: MobileDownload) -> Result<String, HostSourceError> {
                self.stored.fetch_add(1, Ordering::SeqCst);
                Err(HostSourceError::Unanswered)
            }

            fn upload(&self, _: MobileUpload) -> Result<String, HostSourceError> {
                self.stored.fetch_add(1, Ordering::SeqCst);
                Ok("own".into())
            }

            fn copy(&self, _: MobileCopy) -> Result<String, HostSourceError> {
                self.stored.fetch_add(1, Ordering::SeqCst);
                Err(HostSourceError::TooMany)
            }

            fn transfers(&self) -> Result<Option<Vec<MobileTransfer>>, HostSourceError> {
                Ok(self.transfers.clone())
            }

            fn confirm_line(
                &self,
                _: MobileHostLine,
            ) -> Result<MobileHostLineAnswer, HostSourceError> {
                if let Some(home) = &self.lowered {
                    let _ = home.set_host_tools_mode(MobileHostToolsMode::Read);
                }
                self.line.ok_or(HostSourceError::Unanswered)
            }

            fn withdraw_line(&self, _: String) {}
        }

        fn known(id: &str, unverified: bool) -> MobileAssistantHost {
            MobileAssistantHost {
                node_id: id.into(),
                name: "Server".into(),
                unverified,
            }
        }

        struct Setup {
            phone: Arc<PhoneHosts>,
            platform: Arc<Platform>,
            dir: tempfile::TempDir,
        }

        impl Setup {
            fn new(mode: MobileHostToolsMode, platform: Platform) -> TestResult<Self> {
                let dir = tempfile::tempdir()?;
                let home = AppHome::open(&dir.path().join("app"))?;
                home.set_host_tools_mode(mode)?;
                std::fs::create_dir(dir.path().join("files"))?;
                let hub = Arc::new(HostToolsHub::default());
                let setup = Self {
                    phone: Arc::new(PhoneHosts { hub, home }),
                    platform: Arc::new(platform),
                    dir,
                };
                setup.connect();
                Ok(setup)
            }

            fn files(&self) -> PathBuf {
                self.dir.path().join("files")
            }

            fn connect(&self) {
                self.phone
                    .hub
                    .set(Some(self.platform.clone()), self.files());
            }
        }

        fn said<T>(result: Result<T, HostFail>) -> TestResult<String> {
            match result {
                Err(HostFail::Notice(text)) => Ok(text),
                Err(other) => Err(format!("{other:?}").into()),
                Ok(_) => Err("no error".into()),
            }
        }

        fn fails<T>(result: Result<T, HostFail>) -> TestResult<HostFail> {
            result.err().ok_or_else(|| "no error".into())
        }

        fn origin(path: &str) -> FileOrigin {
            FileOrigin {
                export: "home".into(),
                path: path.into(),
            }
        }

        fn fixed_order() -> RunOrder {
            RunOrder {
                profile: "disk".into(),
                folder: "home".into(),
                command: HostCommand::Fixed(vec!["/usr/bin/df".into()]),
            }
        }

        fn upload_order(root: &Path) -> CopyOrder {
            CopyOrder {
                from: CopyFrom::Workspace(LocalPlace {
                    root: root.to_path_buf(),
                    path: PathBuf::from("note.txt"),
                }),
                to: CopyTo::Host {
                    host: HOST.into(),
                    target: origin("note.txt"),
                    rule: TargetRule::NewOnly,
                },
            }
        }

        fn change() -> Change {
            Change {
                change_id: "change-1".into(),
                origin: origin("new"),
                expected: harw_protocol::cloud_files_v2::Expected::Absent,
                op: harw_protocol::cloud_files_v2::ChangeOp::CreateFolder,
            }
        }

        fn shell_profile() -> RunProfile {
            RunProfile {
                id: "shell".into(),
                account: "worker".into(),
                folders: vec!["home".into()],
                mode: RunMode::Shell,
                interpreter: Some(vec!["/bin/bash".into(), "-c".into()]),
            }
        }

        fn proposal() -> ShellProposal {
            ShellProposal {
                host_id: HOST.into(),
                host_name: "Server".into(),
                account: "worker".into(),
                profile: "shell".into(),
                folder: "home".into(),
                line: "uptime".into(),
            }
        }

        fn names(provider: &HostToolProvider) -> Vec<String> {
            provider
                .tools()
                .into_iter()
                .map(|spec| {
                    let ToolSpec::Function(spec) = spec;
                    spec.name.0
                })
                .collect()
        }

        #[tokio::test]
        async fn the_switch_counts_in_every_call_also_after_it_was_lowered() -> TestResult {
            let platform = Platform {
                hosts: vec![known(HOST, false)],
                ..Platform::default()
            };
            let setup = Setup::new(MobileHostToolsMode::ReadAndChange, platform)?;
            let phone = &setup.phone;
            std::fs::write(setup.files().join("note.txt"), "x")?;
            assert!(phone.visit(true).is_ok());

            phone.home.set_host_tools_mode(MobileHostToolsMode::Read)?;
            assert!(phone.entries().await.is_ok());
            let session = SessionId::new();
            let order = upload_order(&setup.files());
            assert_eq!(said(phone.changed(HOST, change()).await)?, READ_ONLY);
            assert_eq!(said(phone.copied(session.clone(), order).await)?, READ_ONLY);
            assert_eq!(said(phone.started(HOST, fixed_order()).await)?, READ_ONLY);

            phone.home.set_host_tools_mode(MobileHostToolsMode::Off)?;
            let order = upload_order(&setup.files());
            assert_eq!(said(phone.entries().await)?, SWITCHED_OFF);
            assert_eq!(said(phone.jobs(None, 0, 0).await)?, SWITCHED_OFF);
            let stat = phone.stat(HOST, &origin("a")).await;
            assert_eq!(said(stat)?, SWITCHED_OFF);
            assert_eq!(said(phone.changed(HOST, change()).await)?, SWITCHED_OFF);
            assert_eq!(said(phone.copied(session, order).await)?, SWITCHED_OFF);
            assert_eq!(
                said(phone.started(HOST, fixed_order()).await)?,
                SWITCHED_OFF
            );
            assert_eq!(setup.platform.stored.load(Ordering::SeqCst), 0);
            Ok(())
        }

        #[test]
        fn only_the_highest_choice_offers_changing_tools() -> TestResult {
            let dir = tempfile::tempdir()?;
            let home = AppHome::open(dir.path())?;
            let contributor = HostToolsContributor::new(Arc::default(), home.clone());
            assert_eq!(names(&contributor.provider()), HOST_READ_TOOLS);
            home.set_host_tools_mode(MobileHostToolsMode::Read)?;
            assert_eq!(names(&contributor.provider()), HOST_READ_TOOLS);
            home.set_host_tools_mode(MobileHostToolsMode::ReadAndChange)?;
            assert_eq!(names(&contributor.provider()).len(), 10);
            Ok(())
        }

        #[tokio::test]
        async fn without_a_host_the_tools_say_how_to_add_one() -> TestResult {
            let setup = Setup::new(MobileHostToolsMode::Read, Platform::default())?;
            assert_eq!(said(setup.phone.entries().await)?, NO_HOST);
            assert_eq!(said(setup.phone.jobs(None, 0, 0).await)?, NO_HOST);
            setup.phone.hub.set(None, setup.files());
            assert_eq!(said(setup.phone.entries().await)?, NOT_AVAILABLE);
            Ok(())
        }

        #[tokio::test]
        async fn an_unverified_host_is_listed_as_unknown_and_never_opened() -> TestResult {
            let platform = Platform {
                hosts: vec![known(HOST, true)],
                ..Platform::default()
            };
            let setup = Setup::new(MobileHostToolsMode::ReadAndChange, platform)?;
            let entries = setup.phone.entries().await.map_err(|_| "no list")?;
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].id, HOST);
            assert_eq!(entries[0].online, None);
            assert!(entries[0].exports.is_none() && entries[0].profiles.is_none());
            let changed = HostFail::Host(HostError::IdentityChanged);
            let stat = setup.phone.stat(HOST, &origin("a")).await;
            assert_eq!(fails(stat)?, changed);
            assert_eq!(fails(setup.phone.changed(HOST, change()).await)?, changed);
            let order = upload_order(&setup.files());
            let copy = setup.phone.copied(SessionId::new(), order).await;
            assert_eq!(fails(copy)?, changed);
            let other = setup.phone.stat("other", &origin("a")).await;
            assert_eq!(said(other)?, HOST_GONE);
            assert_eq!(setup.platform.sources.load(Ordering::SeqCst), 0);
            assert_eq!(setup.platform.stored.load(Ordering::SeqCst), 0);
            Ok(())
        }

        /// The source comes from another core, and nothing here is connected to a server.
        #[tokio::test]
        async fn the_on_device_mode_uses_the_source_of_the_platform() -> TestResult {
            let platform = Platform {
                hosts: vec![known(HOST, false)],
                core: Some(MobileCore::new(vec![3; 32], "Phone".into())?),
                ..Platform::default()
            };
            let setup = Setup::new(MobileHostToolsMode::Read, platform)?;
            // This source has no keys, which is an answer of the source itself.
            for _ in 0..2 {
                let stat = setup.phone.stat(HOST, &origin("a")).await;
                assert_eq!(fails(stat)?, HostFail::Host(HostError::Unsupported));
            }
            assert_eq!(setup.platform.sources.load(Ordering::SeqCst), 1);
            let entries = setup.phone.entries().await.map_err(|_| "no list")?;
            assert_eq!(entries[0].online, None);

            // Changed pins: the open source ends and a new one is made.
            let visit = setup.phone.hub.visit().ok_or("no visit")?;
            let old = visit.opened(HOST).await.map_err(|_| "no source")?;
            setup.connect();
            let ended = old
                .host_call(HostError::Unanswered, |client| async move {
                    client.open().await
                })
                .await;
            assert_eq!(ended, Err(HostError::Offline));
            let stat = setup.phone.stat(HOST, &origin("a")).await;
            assert_eq!(fails(stat)?, HostFail::Host(HostError::Unsupported));
            assert_eq!(setup.platform.sources.load(Ordering::SeqCst), 2);
            assert!(matches!(
                visit.keep_open(HOST, old),
                Err(HostFail::Host(HostError::Offline))
            ));
            assert!(lock(&visit.open).is_empty());
            Ok(())
        }

        #[tokio::test]
        async fn new_sources_end_a_running_question_and_its_late_answer_is_dropped() -> TestResult {
            let (release, hold) = mpsc::channel();
            let platform = Platform {
                hosts: vec![known(HOST, true)],
                hold: Mutex::new(Some(hold)),
                ..Platform::default()
            };
            let setup = Setup::new(MobileHostToolsMode::Read, platform)?;
            let phone = setup.phone.clone();
            let running = tokio::spawn(async move { phone.entries().await });
            while setup.platform.asked.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let old = setup.phone.hub.visit().ok_or("no visit")?;
            setup.connect();
            assert_eq!(fails(running.await?)?, HostFail::Host(HostError::Offline));
            release.send(())?;
            assert!(old.known.lock().await.is_none());
            assert!(setup.phone.entries().await.is_ok());
            assert_eq!(setup.platform.asked.load(Ordering::SeqCst), 2);
            Ok(())
        }

        /// Seals nothing: these tests are not about the keys.
        struct Plain;

        impl KeyWrap for Plain {
            fn wrap(&self, clear: &[u8]) -> Result<Vec<u8>, WrapError> {
                Ok(clear.to_vec())
            }

            fn unwrap(&self, wrapped: &[u8]) -> Result<Zeroizing<Vec<u8>>, WrapError> {
                Ok(Zeroizing::new(wrapped.to_vec()))
            }
        }

        fn record(id: char) -> CommandRecord {
            CommandRecord {
                host: HOST.into(),
                receipt: Receipt {
                    request_id: id.to_string().repeat(32),
                    digest: [7; 32],
                },
                profile: "disk".into(),
                folder: "home".into(),
                started_ms: 1,
            }
        }

        #[tokio::test]
        async fn a_command_is_recorded_before_it_is_sent_and_sent_once() -> TestResult {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("commands");
            let store = Arc::new(TransferStore::open(&path, Arc::new(Plain))?);
            for (id, outcome) in [
                ('a', HostError::Unanswered),
                ('b', HostError::Protocol),
                ('c', HostError::Refused(HostRefusal::OutcomeUnknown)),
            ] {
                let started = launch(store.clone(), record(id), async {
                    assert!(store.commands().is_ok_and(|all| !all.is_empty()));
                    Err(outcome)
                })
                .await
                .map_err(|_| "an unknown outcome is no failure")?;
                assert_eq!(started, id.to_string().repeat(32));
            }
            assert_eq!(store.commands()?.len(), 3);
            for refused in [
                HostError::Offline,
                HostError::Refused(HostRefusal::Busy),
                HostError::Refused(HostRefusal::Unavailable),
            ] {
                let started = launch(store.clone(), record('d'), async { Err(refused) }).await;
                assert_eq!(fails(started)?, HostFail::Host(refused));
                assert_eq!(store.commands()?.len(), 3, "it certainly did not run");
            }

            let second = Arc::new(TransferStore::open(&path, Arc::new(Plain))?);
            let sent = AtomicBool::new(false);
            let started = launch(second, record('e'), async {
                sent.store(true, Ordering::SeqCst);
                Err(HostError::Unanswered)
            })
            .await;
            assert_eq!(said(started)?, COMMANDS_LOST);
            assert!(!sent.load(Ordering::SeqCst));
            Ok(())
        }

        #[test]
        fn only_old_readable_commands_make_room() {
            let day = 24 * 60 * 60 * 1000;
            let now = 100 * day;
            let command = |number: usize, started_ms| {
                let mut record = record('a');
                record.receipt.request_id = format!("{number:032x}");
                record.started_ms = started_ms;
                StoredCommand::Readable(record)
            };
            let unreadable = || StoredCommand::Unreadable {
                request_id: "f".repeat(32),
                error: StoreError::Damaged,
            };
            let mut commands = vec![unreadable(), command(KEPT_COMMANDS + 1, 1)];
            commands.extend((0..KEPT_COMMANDS).map(|number| command(number, 2 * day)));
            commands.push(command(KEPT_COMMANDS + 2, 2));
            assert_eq!(
                outdated(commands, now),
                [KEPT_COMMANDS + 2, KEPT_COMMANDS + 1].map(|number| format!("{number:032x}"))
            );

            let mut commands = vec![unreadable()];
            commands.extend((0..KEPT_COMMANDS).map(|number| command(number, 1)));
            assert!(outdated(commands, now).is_empty(), "the newest ones stay");
            let recent = (0..2 * KEPT_COMMANDS).map(|number| command(number, 90 * day));
            assert!(outdated(recent.collect(), now).is_empty());
        }

        #[tokio::test]
        async fn a_store_full_of_unreadable_commands_loses_none_and_sends_nothing() -> TestResult {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("commands");
            let store = Arc::new(TransferStore::open(&path, Arc::new(Plain))?);
            for number in 0..1000 {
                std::fs::write(path.join(format!("r-{number:032x}")), b"")?;
            }
            let sent = AtomicBool::new(false);
            let started = launch(store.clone(), record('a'), async {
                sent.store(true, Ordering::SeqCst);
                Err(HostError::Unanswered)
            })
            .await;
            assert_eq!(said(started)?, TOO_MANY_COMMANDS);
            assert!(!sent.load(Ordering::SeqCst));
            assert_eq!(store.commands()?.len(), 1000);
            Ok(())
        }

        #[test]
        fn the_receipt_covers_what_the_host_computes() -> TestResult {
            let node = || NodeId::try_from_str(HOST);
            let argv = vec!["/usr/bin/df".to_owned(), "-h".to_owned()];
            let fixed = RunProfile {
                id: "disk".into(),
                mode: RunMode::Argv { argv: argv.clone() },
                interpreter: None,
                ..shell_profile()
            };
            let command = HostCommand::Fixed(argv.clone());
            let (digest, command) = prepared(HOST, fixed, "home", command)?;
            assert!(matches!(command, RunCommand::Argv { argv: sent } if sent == argv));
            let spec = CommandSpec {
                node: node()?,
                profile: "disk".into(),
                cwd: "home".into(),
                argv,
            };
            assert_eq!(Ok(digest), spec.digest());

            let root = RunProfile {
                id: "owner-root-shell".into(),
                account: "root".into(),
                folders: vec![OWNER_HOST_CWD.into()],
                ..shell_profile()
            };
            for (profile, folder) in [(shell_profile(), "home"), (root, OWNER_HOST_CWD)] {
                let reviewed = ExpressionProfile {
                    id: profile.id.clone(),
                    account: profile.account.clone(),
                    cwds: profile.folders.clone(),
                    interpreter: profile.interpreter.clone().unwrap_or_default(),
                };
                let spec = reviewed
                    .spec(node()?, folder.into(), "uptime".into())
                    .map_err(|_| "not a valid line")?;
                let digest = shell_digest(node()?, profile, folder.into(), "uptime".into())?;
                assert_eq!(Ok(digest), spec.digest());
            }
            let old = RunProfile {
                interpreter: None,
                ..shell_profile()
            };
            let digest = shell_digest(node()?, old, "home".into(), "uptime".into());
            assert_eq!(digest, Err(HostError::Unsupported));
            Ok(())
        }

        fn transfer(id: &str, state: MobileTransferState) -> MobileTransfer {
            MobileTransfer {
                id: id.into(),
                kind: None,
                name: None,
                host: None,
                to: None,
                state,
                bytes_done: None,
                bytes_total: Some(0),
                bytes_per_second: None,
                files_total: Some(3),
                files_done: None,
                files_skipped: None,
                files_failed: Some(0),
                folders_failed: None,
            }
        }

        #[test]
        fn what_is_not_known_of_a_transfer_stays_unknown() {
            let failed = MobileTransferState::Failed {
                reason: MobileTransferFailure::OutcomeUnknown,
                can_resume: false,
            };
            let view = transfer_view(transfer("a", failed));
            assert_eq!(
                view.state,
                TransferState::Failed(FailReason::OutcomeUnknown)
            );
            assert!(view.kind.is_none() && view.name.is_none());
            assert_eq!((view.bytes_done, view.bytes_total), (None, Some(0)));
            assert_eq!((view.files_total, view.files_done), (Some(3), None));
            assert_eq!((view.files_failed, view.folders_failed), (Some(0), None));

            let facts = Facts::of(Err(HostError::Offline), Err(HostError::Offline));
            assert_eq!(facts.online, Some(false));
            assert!(facts.exports.is_none() && facts.profiles.is_none());
            let facts = Facts::of(Err(HostError::Busy), Err(HostError::Busy));
            assert_eq!(facts.online, None);
            let none = HostError::Refused(HostRefusal::NotShared);
            let facts = Facts::of(Ok(Vec::new()), Err(none));
            assert_eq!(facts.online, Some(true));
            assert!(facts.profiles.is_some_and(|profiles| profiles.is_empty()));
            let facts = Facts::of(Ok(Vec::new()), Err(HostError::Offline));
            assert!(facts.exports.is_some() && facts.profiles.is_none());
        }

        #[tokio::test]
        async fn only_transfers_of_the_assistant_are_shown_to_it() -> TestResult {
            let platform = Platform {
                hosts: vec![known(HOST, false)],
                transfers: Some(vec![
                    transfer("foreign", MobileTransferState::Running),
                    transfer("own", MobileTransferState::Running),
                ]),
                ..Platform::default()
            };
            let setup = Setup::new(MobileHostToolsMode::ReadAndChange, platform)?;
            let phone = &setup.phone;
            assert!(
                phone
                    .jobs(None, 0, 0)
                    .await
                    .is_ok_and(|jobs| jobs.is_empty())
            );

            std::fs::write(setup.files().join("note.txt"), "x")?;
            let order = upload_order(&setup.files());
            let id = phone.copied(SessionId::new(), order).await;
            assert!(id.is_ok_and(|id| id == "own"));
            let jobs = phone.jobs(None, 0, 0).await.map_err(|_| "no jobs")?;
            assert!(matches!(jobs.as_slice(), [HostJob::Transfer(view)] if view.id == "own"));
            assert!(phone.jobs(Some("own"), 0, 0).await.is_ok());
            let foreign = phone.jobs(Some("foreign"), 0, 0).await;
            assert_eq!(fails(foreign)?, HostFail::UnknownJob);
            Ok(())
        }

        #[tokio::test]
        async fn transfers_that_are_not_loaded_are_not_an_empty_list() -> TestResult {
            let platform = Platform {
                hosts: vec![known(HOST, false)],
                ..Platform::default()
            };
            let setup = Setup::new(MobileHostToolsMode::Read, platform)?;
            remember_started(&setup.files(), "own".into())?;
            let one = setup.phone.jobs(Some("own"), 0, 0).await;
            assert_eq!(said(one)?, TRANSFERS_UNKNOWN);
            assert!(said(setup.phone.jobs(None, 0, 0).await)?.contains("own"));
            // A record of an earlier command cannot be read without the keys.
            std::fs::create_dir(setup.files().join(COMMANDS_DIR))?;
            let commands = setup.phone.jobs(Some("other"), 0, 0).await;
            assert!(!said(commands)?.is_empty());
            Ok(())
        }

        #[test]
        fn a_missing_directory_is_not_made_again_and_old_entries_leave() -> TestResult {
            let dir = tempfile::tempdir()?;
            let gone = dir.path().join("gone");
            remember_started(&gone, "a".into())?;
            assert!(!gone.exists());
            for number in 0..=MAX_STARTED {
                remember_started(dir.path(), number.to_string())?;
            }
            let started = read_started(&dir.path().join(STARTED_FILE))?;
            assert_eq!(started.len(), MAX_STARTED);
            assert_eq!(started[0].id, "1");
            Ok(())
        }

        #[tokio::test]
        async fn a_lost_answer_while_storing_is_unknown() -> TestResult {
            let platform = Platform {
                hosts: vec![known(HOST, false)],
                ..Platform::default()
            };
            let setup = Setup::new(MobileHostToolsMode::ReadAndChange, platform)?;
            let from = || CopyFrom::Host {
                host: HOST.into(),
                origin: origin("a.txt"),
                revision: "r1".into(),
                kind: EntryKind::File,
                size: None,
            };
            let down = |path: &str| CopyOrder {
                from: from(),
                to: CopyTo::Workspace {
                    place: LocalPlace {
                        root: setup.files(),
                        path: path.into(),
                    },
                    rule: harw_sealed_files::transfer::LocalRule::NewOnly,
                },
            };
            let protected = setup.phone.copied(SessionId::new(), down(".git/a")).await;
            assert_eq!(said(protected)?, PROTECTED);
            assert_eq!(setup.platform.stored.load(Ordering::SeqCst), 0);
            let lost = setup.phone.copied(SessionId::new(), down("a.txt")).await;
            assert_eq!(fails(lost)?, HostFail::Host(HostError::Unanswered));
            let across = CopyOrder {
                from: from(),
                to: CopyTo::Host {
                    host: HOST.into(),
                    target: origin("b.txt"),
                    rule: TargetRule::KeepBoth,
                },
            };
            let full = setup.phone.copied(SessionId::new(), across).await;
            assert_eq!(said(full)?, TOO_MANY);
            let attached = CopyOrder {
                from: CopyFrom::Attachment("photo.jpg".into()),
                to: CopyTo::Host {
                    host: HOST.into(),
                    target: origin("photo.jpg"),
                    rule: TargetRule::NewOnly,
                },
            };
            let attached = setup.phone.copied(SessionId::new(), attached).await;
            assert_eq!(said(attached)?, NO_ATTACHMENTS);
            assert_eq!(setup.platform.stored.load(Ordering::SeqCst), 2);
            Ok(())
        }

        #[test]
        fn a_folder_is_copied_completely_or_not_at_all() -> TestResult {
            let dir = tempfile::tempdir()?;
            std::fs::create_dir_all(dir.path().join("a/b"))?;
            std::fs::write(dir.path().join("a/b/c"), "x")?;
            let place = |path: &str| LocalPlace {
                root: dir.path().to_path_buf(),
                path: path.into(),
            };
            let tree = local_tree(&place("a")).map_err(|_| "no tree")?;
            assert_eq!(tree.folders, ["", "b"]);
            assert_eq!(tree.files, ["b/c"]);
            assert_eq!(fails(local_tree(&place("x")))?, LocalError::Gone.into());
            std::os::unix::fs::symlink("/etc", dir.path().join("a/link"))?;
            assert_eq!(said(local_tree(&place("a")))?, UNUSABLE_FOLDER);
            assert!(local_tree(&place("a/link/passwd")).is_err());
            Ok(())
        }

        #[test]
        fn staged_attachments_stay_while_a_transfer_may_need_them() -> TestResult {
            let dir = tempfile::tempdir()?;
            let staged = |name: &str, transfer: Option<&str>| -> TestResult<PathBuf> {
                let folder = dir.path().join(name);
                std::fs::create_dir(&folder)?;
                if let Some(id) = transfer {
                    std::fs::write(folder.join(STAGED_TRANSFER), id)?;
                }
                Ok(folder)
            };
            let done = staged("1", Some("done"))?;
            let running = staged("2", Some("running"))?;
            let missing = staged("3", Some("missing"))?;
            let fresh = staged("4", None)?;
            let transfers = [
                transfer("done", MobileTransferState::Done),
                transfer("running", MobileTransferState::Running),
            ];
            let now = SystemTime::now();
            tidy_staging(dir.path(), &transfers, now)?;
            assert!(!done.exists());
            assert!(running.exists() && missing.exists() && fresh.exists());
            tidy_staging(dir.path(), &transfers, now + STAGING_KEEP * 2)?;
            assert!(running.exists() && !missing.exists() && !fresh.exists());
            Ok(())
        }

        async fn answer(
            line: Option<MobileHostLineAnswer>,
            account: &str,
            lowered: bool,
        ) -> TestResult<Confirmation> {
            let mut setup = Setup::new(MobileHostToolsMode::ReadAndChange, Platform::default())?;
            setup.platform = Arc::new(Platform {
                line,
                lowered: lowered.then(|| setup.phone.home.clone()),
                ..Platform::default()
            });
            setup.connect();
            let visit = setup.phone.hub.visit().ok_or("no visit")?;
            let facts = Facts {
                profiles: Some(vec![RunProfile {
                    account: account.into(),
                    ..shell_profile()
                }]),
                ..Facts::default()
            };
            let slot = HostFacts {
                last: Mutex::new(Some((Instant::now(), facts))),
                ..HostFacts::default()
            };
            lock(&visit.facts).insert(HOST.into(), Arc::new(slot));
            Ok(setup.phone.confirmed(proposal()).await)
        }

        #[tokio::test]
        async fn only_a_person_confirms_a_line() -> TestResult {
            let yes = Some(MobileHostLineAnswer::Confirmed);
            assert_eq!(answer(yes, "worker", false).await?, Confirmation::Confirmed);
            let no = Some(MobileHostLineAnswer::Declined);
            assert_eq!(answer(no, "worker", false).await?, Confirmation::Declined);
            for (line, account, lowered) in [
                (None, "worker", false),
                (Some(MobileHostLineAnswer::NoPerson), "worker", false),
                // Another account than the one that was shown.
                (yes, "root", false),
                // The switch was lowered while the window was open.
                (yes, "worker", true),
            ] {
                let answer = answer(line, account, lowered).await?;
                assert_eq!(answer, Confirmation::NoPerson);
            }
            Ok(())
        }

        /// One host with one text.
        struct OneText;

        const TEXT: &str = "one\ntwo\n";

        impl HostFiles for OneText {
            fn hosts(&self) -> HostFuture<'_, Vec<HostEntry>> {
                Box::pin(async {
                    Ok(vec![HostEntry {
                        id: HOST.into(),
                        name: "Server".into(),
                        online: Some(true),
                        exports: Some(vec![HostExport {
                            id: "home".into(),
                            label: "Home".into(),
                            absolute_path: None,
                            writable: true,
                            may_allow_writing: false,
                        }]),
                        profiles: None,
                    }])
                })
            }

            fn find<'a>(&'a self, _: &'a str, _: &'a HostQuery) -> HostFuture<'a, SearchResult> {
                Box::pin(async { Err(HostError::Offline.into()) })
            }

            fn stat<'a>(&'a self, _: &'a str, _: &'a FileOrigin) -> HostFuture<'a, FileRow> {
                Box::pin(async { Err(HostError::Offline.into()) })
            }

            fn read_text<'a>(
                &'a self,
                _: &'a str,
                _: &'a FileOrigin,
                offset: u64,
            ) -> HostFuture<'a, TextPiece> {
                Box::pin(async move {
                    Ok(TextPiece {
                        revision: "r1".into(),
                        digest: *ContentDigest::of(TEXT.as_bytes()).as_bytes(),
                        size: TEXT.len() as u64,
                        offset,
                        text: TEXT.into(),
                    })
                })
            }

            fn change<'a>(&'a self, _: &'a str, _: &'a Change) -> HostFuture<'a, ChangeResult> {
                Box::pin(async { Err(HostError::Offline.into()) })
            }

            fn copy<'a>(
                &'a self,
                _: &'a ToolExecutionContext,
                _: CopyOrder,
            ) -> HostFuture<'a, String> {
                Box::pin(async { Err(HostError::Offline.into()) })
            }

            fn run<'a>(&'a self, _: &'a str, _: RunOrder) -> HostFuture<'a, String> {
                Box::pin(async { Err(HostError::Offline.into()) })
            }

            fn status<'a>(
                &'a self,
                _: Option<&'a str>,
                _: u64,
                _: u64,
            ) -> HostFuture<'a, Vec<HostJob>> {
                Box::pin(async { Ok(Vec::new()) })
            }
        }

        #[tokio::test]
        async fn the_question_of_an_edit_shows_host_path_and_difference() -> TestResult {
            let digest = hex::encode(ContentDigest::of(TEXT.as_bytes()).as_bytes());
            let edit = |revision: String| {
                serde_json::json!({
                    "host": HOST, "export": "home", "path": "a.txt", "revision": revision,
                    "old_text": "two", "new_text": "three",
                })
            };
            let tool = || HOSTS_EDIT_TOOL.to_owned();
            let review = review_with(&OneText, tool(), edit(format!("r1.{digest}"))).await;
            let Some(MobileHostReview::Ready { question }) = review else {
                return Err("no question".into());
            };
            assert_eq!(question.action, MobileHostAction::EditFile);
            assert_eq!(question.host.as_deref(), Some("Server"));
            assert_eq!(question.host_id.as_deref(), Some(HOST));
            assert!(question.path.is_some_and(|place| place.path == "a.txt"));
            let changes = question.changes.ok_or("no difference")?;
            assert!(changes.diff.contains("-two") && changes.diff.contains("+three"));
            assert_eq!((changes.added, changes.removed), (1, 1));

            let old = review_with(&OneText, tool(), edit(format!("r0.{digest}"))).await;
            assert!(matches!(old, Some(MobileHostReview::Refused { .. })));
            let read = HOSTS_READ_TOOL.to_owned();
            assert!(
                review_with(&OneText, read, edit("r1".into()))
                    .await
                    .is_none()
            );
            Ok(())
        }
    }
}

/// Places in the assistant's own workspace, which the platform cannot open: a copy names them
/// with a prefix, and everything else goes to the platform untouched.
///
/// Every component is opened without following links, because the assistant can change the
/// workspace while a transfer runs. Only functions that also exist on Android are used.
#[cfg(all(unix, feature = "local-host"))]
mod workspace {
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::AsFd;
    use std::path::{Component, Path, PathBuf};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
    use std::time::SystemTime;

    use harw_fsutil::{
        EntryType, OpenMode, entry_type_at, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow,
        rename_at, same_file_at, unlink_at,
    };
    use harw_tool_hosts::is_protected;
    use serde::{Deserialize, Serialize};

    use crate::{MobileLocalRule, TransferFileError, TransferFiles, TransferSink, TransferSource};

    type Result<T> = std::result::Result<T, TransferFileError>;

    const PREFIX: &str = "harw-workspace:";
    const PIECE: u32 = 1024 * 1024;
    const MAX_NAMES: u32 = 1000;

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn file_error(error: io::Error) -> TransferFileError {
        match error.kind() {
            io::ErrorKind::NotFound => TransferFileError::Gone,
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => TransferFileError::NoSpace,
            io::ErrorKind::AlreadyExists => TransferFileError::Exists,
            _ => TransferFileError::Failed,
        }
    }

    /// A path beneath a folder. The last component is what is read or written.
    #[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Place {
        root: String,
        path: Vec<String>,
    }

    impl Place {
        /// `None` for a path that is not plain text or leads elsewhere.
        pub(super) fn text(root: &Path, path: &Path) -> Option<String> {
            let place = Self {
                root: root.to_str()?.to_owned(),
                path: path
                    .components()
                    .map(|part| match part {
                        Component::Normal(name) => name.to_str().map(str::to_owned),
                        _ => None,
                    })
                    .collect::<Option<_>>()?,
            };
            if !place.is_valid() {
                return None;
            }
            Some(format!("{PREFIX}{}", serde_json::to_string(&place).ok()?))
        }

        /// `None` for a place of the platform.
        pub(super) fn parse(text: &str) -> Option<Result<Self>> {
            let json = text.strip_prefix(PREFIX)?;
            Some(
                serde_json::from_str::<Self>(json)
                    .ok()
                    .filter(Self::is_valid)
                    .ok_or(TransferFileError::Failed),
            )
        }

        fn is_valid(&self) -> bool {
            self.root.starts_with('/')
                && !self.root.contains('\0')
                && !self.path.is_empty()
                && self.path.iter().all(|name| {
                    !matches!(name.as_str(), "" | "." | "..") && !name.contains(['/', '\0'])
                })
        }

        /// As for the other tools: nothing is written into the state of git or harw.
        fn writable(&self) -> Result<()> {
            if is_protected(&self.path.iter().collect::<PathBuf>()) {
                return Err(TransferFileError::Failed);
            }
            Ok(())
        }

        fn name(&self) -> &str {
            self.path.last().map_or("", String::as_str)
        }

        /// The folder that holds the last component. `None` if it does not exist.
        fn parent(&self, create: bool) -> Result<Option<File>> {
            let count = self.path.len().saturating_sub(1);
            self.descend(&self.path[..count], create)
        }

        fn descend(&self, names: &[String], create: bool) -> Result<Option<File>> {
            let root = open_dir_nofollow(Path::new(&self.root)).map_err(file_error)?;
            let mut folder = File::from(root);
            for name in names {
                let name = Path::new(name);
                if create {
                    mkdir_at(folder.as_fd(), name, 0o755).map_err(file_error)?;
                }
                match entry_type_at(folder.as_fd(), name).map_err(file_error)? {
                    Some(EntryType::Dir) => {}
                    Some(_) => return Err(TransferFileError::Exists),
                    None => return Ok(None),
                }
                folder = open_dir_at(folder.as_fd(), name).map_err(file_error)?;
            }
            Ok(Some(folder))
        }

        fn sink(self, rule: MobileLocalRule) -> Result<WorkspaceSink> {
            self.writable()?;
            let json = serde_json::to_vec(&self).map_err(|_| TransferFileError::Failed)?;
            let digest = blake3::hash(&json).to_hex();
            Ok(WorkspaceSink {
                temporary: format!(".harw-part-{}", &digest.as_str()[..16]),
                place: self,
                rule,
                unfinished: Mutex::default(),
            })
        }
    }

    /// `report.pdf`, `report (2).pdf`, ...
    fn numbered(name: &str, number: u32) -> String {
        match name.rsplit_once('.') {
            _ if number < 2 => name.to_owned(),
            Some((stem, extension)) if !stem.is_empty() => {
                format!("{stem} ({number}).{extension}")
            }
            _ => format!("{name} ({number})"),
        }
    }

    // --- Reading ---------------------------------------------------------

    struct WorkspaceSource(Mutex<Reading>);

    struct Reading {
        file: File,
        size: u64,
        modified: Option<SystemTime>,
        read: u64,
    }

    impl WorkspaceSource {
        fn open(place: &Place) -> Result<Self> {
            let folder = place.parent(false)?.ok_or(TransferFileError::Gone)?;
            let name = Path::new(place.name());
            match entry_type_at(folder.as_fd(), name).map_err(file_error)? {
                Some(EntryType::File) => {}
                Some(_) => return Err(TransferFileError::Failed),
                None => return Err(TransferFileError::Gone),
            }
            let file =
                open_beneath(folder.as_fd(), name, OpenMode::read_only()).map_err(file_error)?;
            let metadata = file.metadata().map_err(file_error)?;
            if !metadata.is_file() {
                return Err(TransferFileError::Failed);
            }
            Ok(Self(Mutex::new(Reading {
                file,
                size: metadata.len(),
                modified: metadata.modified().ok(),
                read: 0,
            })))
        }
    }

    impl TransferSource for WorkspaceSource {
        fn size(&self) -> Result<Option<u64>> {
            Ok(Some(lock(&self.0).size))
        }

        fn read(&self, max: u32) -> Result<Vec<u8>> {
            let mut reading = lock(&self.0);
            let mut bytes = Vec::new();
            (&reading.file)
                .take(u64::from(max.min(PIECE)))
                .read_to_end(&mut bytes)
                .map_err(file_error)?;
            reading.read = reading.read.saturating_add(bytes.len() as u64);
            if bytes.is_empty() && max > 0 {
                let metadata = reading.file.metadata().map_err(file_error)?;
                if reading.read != reading.size
                    || metadata.len() != reading.size
                    || metadata.modified().ok() != reading.modified
                {
                    return Err(TransferFileError::Changed);
                }
            }
            Ok(bytes)
        }
    }

    // --- Writing ---------------------------------------------------------

    struct WorkspaceSink {
        place: Place,
        rule: MobileLocalRule,
        /// The same after a restart, so that a leftover is found again.
        temporary: String,
        unfinished: Mutex<Option<Unfinished>>,
    }

    struct Unfinished {
        folder: File,
        file: File,
    }

    impl WorkspaceSink {
        fn temporary(&self) -> &Path {
            Path::new(&self.temporary)
        }

        /// Removes what an earlier run left. Something else under this name stays.
        fn clear(&self, folder: &File) -> Result<()> {
            match entry_type_at(folder.as_fd(), self.temporary()).map_err(file_error)? {
                None => Ok(()),
                Some(EntryType::File) => {
                    unlink_at(folder.as_fd(), self.temporary()).map_err(file_error)
                }
                Some(_) => Err(TransferFileError::Failed),
            }
        }

        /// Reserves the name with an own empty file, because a rename would replace whatever is
        /// there.
        fn publish_new(&self, folder: &File, name: &Path) -> Result<()> {
            let reserved = open_beneath(folder.as_fd(), name, OpenMode::write_create_new(0o600))
                .map_err(file_error)?;
            let own = || {
                same_file_at(folder.as_fd(), name, &reserved).unwrap_or(false)
                    && reserved
                        .metadata()
                        .is_ok_and(|metadata| metadata.len() == 0)
            };
            if !own() {
                return Err(TransferFileError::Exists);
            }
            rename_at(folder.as_fd(), self.temporary(), name).map_err(|error| {
                if own() {
                    let _ = unlink_at(folder.as_fd(), name);
                }
                file_error(error)
            })
        }

        /// The name an earlier run of this rule published under, if it did.
        fn published(&self, folder: &File) -> Result<Option<String>> {
            let taken = |name: &str| {
                entry_type_at(folder.as_fd(), Path::new(name))
                    .map(|kind| kind.is_some())
                    .map_err(file_error)
            };
            let mut last = None;
            for number in 1..=MAX_NAMES {
                let name = numbered(self.place.name(), number);
                if !taken(&name)? {
                    break;
                }
                last = Some(name);
                if self.rule != MobileLocalRule::KeepBoth {
                    break;
                }
            }
            Ok(last)
        }
    }

    impl TransferSink for WorkspaceSink {
        fn holds(&self, size: u64, digest: Vec<u8>) -> Result<bool> {
            let Some(folder) = self.place.parent(false)? else {
                return Ok(false);
            };
            let Some(name) = self.published(&folder)? else {
                return Ok(false);
            };
            let name = Path::new(&name);
            if entry_type_at(folder.as_fd(), name).map_err(file_error)? != Some(EntryType::File) {
                return Ok(false);
            }
            let mut file =
                open_beneath(folder.as_fd(), name, OpenMode::read_only()).map_err(file_error)?;
            let metadata = file.metadata().map_err(file_error)?;
            if !metadata.is_file() || metadata.len() != size {
                return Ok(false);
            }
            let mut hasher = blake3::Hasher::new();
            io::copy(&mut file, &mut hasher).map_err(file_error)?;
            Ok(hasher.finalize().as_bytes()[..] == digest[..])
        }

        fn restart(&self) -> Result<()> {
            let mut unfinished = lock(&self.unfinished);
            *unfinished = None;
            let folder = self.place.parent(true)?.ok_or(TransferFileError::Gone)?;
            self.clear(&folder)?;
            let mode = OpenMode::write_create_new(0o600);
            let file = open_beneath(folder.as_fd(), self.temporary(), mode).map_err(file_error)?;
            *unfinished = Some(Unfinished { folder, file });
            Ok(())
        }

        fn write(&self, bytes: Vec<u8>) -> Result<()> {
            let mut unfinished = lock(&self.unfinished);
            let unfinished = unfinished.as_mut().ok_or(TransferFileError::Failed)?;
            unfinished.file.write_all(&bytes).map_err(file_error)
        }

        fn finish(&self) -> Result<()> {
            let Unfinished { folder, file } = lock(&self.unfinished)
                .take()
                .ok_or(TransferFileError::Failed)?;
            file.sync_all().map_err(file_error)?;
            if !same_file_at(folder.as_fd(), self.temporary(), &file).map_err(file_error)? {
                return Err(TransferFileError::Failed);
            }
            let name = Path::new(self.place.name());
            match self.rule {
                MobileLocalRule::Replace => {
                    match entry_type_at(folder.as_fd(), name).map_err(file_error)? {
                        None | Some(EntryType::File) => {}
                        Some(_) => return Err(TransferFileError::Exists),
                    }
                    rename_at(folder.as_fd(), self.temporary(), name).map_err(file_error)?;
                }
                MobileLocalRule::NewOnly | MobileLocalRule::Skip => {
                    self.publish_new(&folder, name)?;
                }
                MobileLocalRule::KeepBoth => {
                    let mut names = (1..=MAX_NAMES).map(|it| numbered(self.place.name(), it));
                    loop {
                        let name = names.next().ok_or(TransferFileError::Exists)?;
                        match self.publish_new(&folder, Path::new(&name)) {
                            Err(TransferFileError::Exists) => {}
                            published => break published?,
                        }
                    }
                }
            }
            // The content is synced; a lost name is found by the next run.
            let _ = folder.sync_all();
            Ok(())
        }

        fn discard(&self) -> Result<()> {
            *lock(&self.unfinished) = None;
            match self.place.parent(false)? {
                Some(folder) => self.clear(&folder),
                None => Ok(()),
            }
        }
    }

    // --- Files of the transfers ------------------------------------------

    struct WithWorkspace(Arc<dyn TransferFiles>);

    pub(crate) fn with_workspace(files: Arc<dyn TransferFiles>) -> Arc<dyn TransferFiles> {
        Arc::new(WithWorkspace(files))
    }

    impl TransferFiles for WithWorkspace {
        fn check(&self, place: String, rule: MobileLocalRule, size: Option<u64>) -> Result<()> {
            let Some(own) = Place::parse(&place) else {
                return self.0.check(place, rule, size);
            };
            let own = own?;
            own.writable()?;
            let Some(folder) = own.parent(false)? else {
                return Ok(());
            };
            let present =
                entry_type_at(folder.as_fd(), Path::new(own.name())).map_err(file_error)?;
            match (present, rule) {
                (None, _)
                | (Some(_), MobileLocalRule::KeepBoth)
                | (Some(EntryType::File), MobileLocalRule::Replace) => Ok(()),
                (
                    Some(_),
                    MobileLocalRule::NewOnly | MobileLocalRule::Skip | MobileLocalRule::Replace,
                ) => Err(TransferFileError::Exists),
            }
        }

        fn create_folder(&self, place: String) -> Result<()> {
            let Some(own) = Place::parse(&place) else {
                return self.0.create_folder(place);
            };
            let own = own?;
            own.writable()?;
            own.descend(&own.path, true)?
                .map(drop)
                .ok_or(TransferFileError::Gone)
        }

        fn open_source(&self, place: String) -> Result<Arc<dyn TransferSource>> {
            match Place::parse(&place) {
                None => self.0.open_source(place),
                Some(own) => Ok(Arc::new(WorkspaceSource::open(&own?)?)),
            }
        }

        fn open_sink(&self, place: String, rule: MobileLocalRule) -> Result<Arc<dyn TransferSink>> {
            match Place::parse(&place) {
                None => self.0.open_sink(place, rule),
                Some(own) => Ok(Arc::new(own?.sink(rule)?)),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::fs;
        use std::os::unix::fs::symlink;

        use super::*;

        type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

        /// The platform knows only its own places.
        #[derive(Default)]
        struct Platform(Mutex<Vec<String>>);

        impl TransferFiles for Platform {
            fn check(&self, place: String, _: MobileLocalRule, _: Option<u64>) -> Result<()> {
                lock(&self.0).push(place);
                Ok(())
            }

            fn create_folder(&self, place: String) -> Result<()> {
                lock(&self.0).push(place);
                Ok(())
            }

            fn open_source(&self, place: String) -> Result<Arc<dyn TransferSource>> {
                lock(&self.0).push(place);
                Err(TransferFileError::Locked)
            }

            fn open_sink(
                &self,
                place: String,
                _: MobileLocalRule,
            ) -> Result<Arc<dyn TransferSink>> {
                lock(&self.0).push(place);
                Err(TransferFileError::Locked)
            }
        }

        fn files() -> Arc<dyn TransferFiles> {
            with_workspace(Arc::new(Platform::default()))
        }

        fn place(root: &Path, path: &str) -> TestResult<String> {
            Ok(Place::text(root, Path::new(path)).ok_or("no place")?)
        }

        fn save(root: &Path, path: &str, rule: MobileLocalRule, text: &str) -> TestResult {
            let sink = files().open_sink(place(root, path)?, rule)?;
            sink.restart()?;
            sink.write(text.as_bytes().to_vec())?;
            Ok(sink.finish()?)
        }

        #[test]
        fn other_places_go_to_the_platform_untouched() -> TestResult {
            let platform = Arc::new(Platform::default());
            let files = with_workspace(platform.clone());
            let uri = "content://documents/tree/a";
            files.check(uri.into(), MobileLocalRule::NewOnly, None)?;
            files.create_folder(uri.into())?;
            let source = files.open_source(uri.into());
            assert_eq!(source.err(), Some(TransferFileError::Locked));
            let sink = files.open_sink(uri.into(), MobileLocalRule::Skip);
            assert_eq!(sink.err(), Some(TransferFileError::Locked));
            assert_eq!(*lock(&platform.0), [uri; 4]);
            Ok(())
        }

        #[test]
        fn a_place_is_read_strictly() {
            for wrong in [
                "",
                "{}",
                r#"{"root":"ws","path":["a"]}"#,
                r#"{"root":"/ws","path":[]}"#,
                r#"{"root":"/ws","path":[""]}"#,
                r#"{"root":"/ws","path":[".."]}"#,
                r#"{"root":"/ws","path":["a/b"]}"#,
                r#"{"root":"/ws","path":["a\u0000"]}"#,
                r#"{"root":"/ws","path":["a"],"more":1}"#,
            ] {
                let place = Place::parse(&format!("{PREFIX}{wrong}"));
                assert!(
                    matches!(place, Some(Err(TransferFileError::Failed))),
                    "{wrong}"
                );
            }
            assert!(Place::text(Path::new("/ws"), Path::new("../a")).is_none());
            assert!(Place::text(Path::new("ws"), Path::new("a")).is_none());
        }

        #[test]
        fn a_link_that_was_swapped_in_leads_nowhere() -> TestResult {
            let dir = tempfile::tempdir()?;
            let (root, outside) = (dir.path().join("ws"), dir.path().join("outside"));
            fs::create_dir(&root)?;
            fs::create_dir(&outside)?;
            fs::write(outside.join("secret"), "secret")?;
            symlink(&outside, root.join("folder"))?;
            symlink(outside.join("secret"), root.join("file"))?;
            let files = files();
            for path in ["folder/secret", "file"] {
                assert!(files.open_source(place(&root, path)?).is_err(), "{path}");
            }
            assert!(save(&root, "folder/new", MobileLocalRule::NewOnly, "x").is_err());
            assert!(save(&root, "file", MobileLocalRule::Replace, "x").is_err());
            assert!(files.create_folder(place(&root, "folder/new")?).is_err());
            assert_eq!(fs::read_to_string(outside.join("secret"))?, "secret");
            assert_eq!(fs::read_dir(&outside)?.count(), 1);
            Ok(())
        }

        #[test]
        fn protected_places_are_refused() -> TestResult {
            let dir = tempfile::tempdir()?;
            let files = files();
            for path in [".git/config", "a/.harw/state"] {
                let place = place(dir.path(), path)?;
                let rule = MobileLocalRule::Replace;
                assert!(files.check(place.clone(), rule, None).is_err());
                assert!(files.create_folder(place.clone()).is_err());
                assert!(files.open_sink(place, rule).is_err());
            }
            assert_eq!(fs::read_dir(dir.path())?.count(), 0);
            Ok(())
        }

        #[test]
        fn a_file_is_replaced_only_when_the_rule_says_so() -> TestResult {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let read = |name: &str| fs::read_to_string(root.join("sub").join(name));
            let files = files();
            files.check(place(root, "sub/a.txt")?, MobileLocalRule::NewOnly, None)?;
            save(root, "sub/a.txt", MobileLocalRule::NewOnly, "one")?;
            for rule in [MobileLocalRule::NewOnly, MobileLocalRule::Skip] {
                let checked = files.check(place(root, "sub/a.txt")?, rule, None);
                assert_eq!(checked, Err(TransferFileError::Exists));
                assert!(save(root, "sub/a.txt", rule, "two").is_err());
            }
            assert_eq!(read("a.txt")?, "one");
            save(root, "sub/a.txt", MobileLocalRule::KeepBoth, "two")?;
            save(root, "sub/a.txt", MobileLocalRule::KeepBoth, "three")?;
            assert_eq!(
                (read("a (2).txt")?, read("a (3).txt")?),
                ("two".into(), "three".into())
            );
            save(root, "sub/a.txt", MobileLocalRule::Replace, "four")?;
            assert_eq!(read("a.txt")?, "four");
            fs::create_dir(root.join("folder"))?;
            assert!(save(root, "folder", MobileLocalRule::Replace, "x").is_err());
            assert!(root.join("folder").is_dir());
            Ok(())
        }

        #[test]
        fn an_interrupted_download_starts_again_and_is_found_when_it_was_published() -> TestResult {
            let dir = tempfile::tempdir()?;
            let place = place(dir.path(), "a.txt")?;
            let files = files();
            let first = files.open_sink(place.clone(), MobileLocalRule::NewOnly)?;
            first.restart()?;
            first.write(b"half".to_vec())?;
            drop(first);
            assert!(!dir.path().join("a.txt").exists());

            let second = files.open_sink(place.clone(), MobileLocalRule::NewOnly)?;
            let digest = blake3::hash(b"whole").as_bytes().to_vec();
            assert!(!second.holds(5, digest.clone())?);
            assert_eq!(second.finish(), Err(TransferFileError::Failed));
            second.restart()?;
            second.write(b"whole".to_vec())?;
            second.finish()?;
            assert_eq!(fs::read(dir.path().join("a.txt"))?, b"whole");
            assert_eq!(fs::read_dir(dir.path())?.count(), 1);

            let third = files.open_sink(place, MobileLocalRule::NewOnly)?;
            assert!(third.holds(5, digest.clone())?);
            assert!(!third.holds(5, vec![0; 32])?);
            assert!(!third.holds(4, digest)?);
            third.restart()?;
            third.discard()?;
            assert_eq!(fs::read_dir(dir.path())?.count(), 1);
            Ok(())
        }

        #[test]
        fn a_source_that_changes_while_it_is_read_is_refused() -> TestResult {
            let dir = tempfile::tempdir()?;
            fs::write(dir.path().join("a"), "one")?;
            let place = place(dir.path(), "a")?;
            let source = files().open_source(place.clone())?;
            assert_eq!(source.size()?, Some(3));
            assert_eq!(source.read(2)?, b"on");
            assert_eq!(source.read(2)?, b"e");
            assert!(source.read(2)?.is_empty());

            let source = files().open_source(place)?;
            source.read(8)?;
            fs::write(dir.path().join("a"), "longer")?;
            source.read(8)?;
            assert_eq!(source.read(8), Err(TransferFileError::Changed));
            Ok(())
        }
    }
}
